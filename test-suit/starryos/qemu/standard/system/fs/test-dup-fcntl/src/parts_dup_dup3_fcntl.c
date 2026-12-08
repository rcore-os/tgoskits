#include "test_framework.h"
#include "test_helpers.h"
#include <fcntl.h>
#include <limits.h>
#include <sched.h>
#include <signal.h>
#include <sys/mman.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/sendfile.h>
#include <sys/syscall.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>

#ifndef F_DUPFD_CLOEXEC
#define F_DUPFD_CLOEXEC 1030
#endif

static int check_sendfile_to_fifo_with_append(void)
{
    int fail = 0;
    char directory[] = "/tmp/dup-fcntl-fifo-XXXXXX";
    CHECK(mkdtemp(directory) != NULL, "创建 FIFO 测试目录");
    if (fail) return fail;

    int dir = open(directory, O_RDONLY | O_DIRECTORY);
    CHECK(dir >= 0, "打开 FIFO 测试目录");
    if (dir >= 0) {
        CHECK_RET(mkfifoat(dir, "out", 0600), 0, "创建命名 FIFO");
        int reader = openat(dir, "out", O_RDONLY | O_NONBLOCK);
        int writer = openat(dir, "out", O_WRONLY | O_NONBLOCK);
        int input = open(TMPFILE, O_RDONLY);
        CHECK(reader >= 0 && writer >= 0 && input >= 0, "打开 FIFO 和输入文件");
        if (reader >= 0 && writer >= 0 && input >= 0) {
            CHECK_RET(fcntl(writer, F_SETFL, O_APPEND | O_NONBLOCK), 0,
                      "为命名 FIFO 设置 O_APPEND");
            CHECK_RET(syscall(SYS_sendfile, writer, input, NULL, 5), 5,
                      "sendfile 允许写入带 O_APPEND 的命名 FIFO");
            char data[5] = {0};
            CHECK_RET(read(reader, data, sizeof(data)), 5, "从 FIFO 读出完整数据");
            CHECK(memcmp(data, "start", sizeof(data)) == 0, "FIFO 收到原始文件内容");
        }
        if (input >= 0) close(input);
        if (writer >= 0) close(writer);
        if (reader >= 0) close(reader);
        unlinkat(dir, "out", 0);
        close(dir);
    }
    rmdir(directory);
    return fail;
}

static void check_sendfile_offset_writeback(int output, int input)
{
    enum { transfer_size = 8193 };
    size_t page_size = (size_t)sysconf(_SC_PAGESIZE);
    off_t *offset = mmap(NULL, page_size, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(offset != MAP_FAILED, "分配 sendfile 偏移页");
    if (offset == MAP_FAILED) return;

    *offset = 1;
    int protection = mprotect(offset, page_size, PROT_READ);
    CHECK_RET(protection, 0, "将 sendfile 偏移页改为只读");
    if (protection != 0) {
        munmap(offset, page_size);
        return;
    }

    CHECK_ERR(syscall(SYS_sendfile, output, input, offset, 1), EFAULT,
              "追加拒绝后仍尝试写回 sendfile 偏移");
    CHECK_RET(*offset, 1, "写回失败后保留用户偏移");
    CHECK_RET(lseek(output, 0, SEEK_CUR), 1, "追加拒绝后保留输出文件位置");
    struct stat status = {0};
    CHECK_RET(fstat(output, &status), 0, "查询追加目标");
    CHECK_RET(status.st_size, 5, "追加拒绝后输出文件长度不变");
    CHECK_ERR(syscall(SYS_sendfile, output, -1, offset, 1), EFAULT,
              "sendfile 偏移写回错误优先于 EBADF");

    int src = (int)syscall(SYS_memfd_create, "sendfile-src", 0);
    int dst = (int)syscall(SYS_memfd_create, "sendfile-dst", 0);
    CHECK(src >= 0 && dst >= 0, "创建 sendfile 大块传输文件");
    if (src >= 0 && dst >= 0) {
        CHECK_RET(ftruncate(src, transfer_size + 1), 0, "准备跨多个传输块的输入");
        CHECK_RET(pwrite(src, "x", 1, transfer_size), 1, "写入输入文件末字节");
        CHECK_ERR(syscall(SYS_sendfile, dst, src, offset, 0), EFAULT,
                  "零长度 sendfile 仍尝试写回偏移");
        CHECK_ERR(syscall(SYS_sendfile, dst, src, offset, transfer_size), EFAULT,
                  "传输完成后报告 sendfile 偏移写回错误");
        CHECK_RET(lseek(dst, 0, SEEK_CUR), transfer_size, "写回失败前已完成全部传输");
        char last = 0;
        CHECK_RET(pread(dst, &last, 1, transfer_size - 1), 1, "读回目标文件末字节");
        CHECK(last == 'x', "写回失败保留已传输的数据");

        off_t writable_offset = 1;
        CHECK_RET(lseek(dst, 0, SEEK_SET), 0, "重置目标文件位置");
        CHECK_RET(syscall(SYS_sendfile, dst, src, &writable_offset, transfer_size),
                  transfer_size, "偏移可写时完整传输");
        CHECK_RET(writable_offset, transfer_size + 1, "写回 sendfile 最终偏移");
        CHECK_RET(lseek(src, 0, SEEK_CUR), 0, "显式偏移不移动输入文件位置");
    }
    if (src >= 0) close(src);
    if (dst >= 0) close(dst);
    munmap(offset, page_size);
}

static int check_memfd_append(int input)
{
    int fail = 0;
    int fd = (int)syscall(SYS_memfd_create, "dup-fcntl-append", MFD_ALLOW_SEALING);
    CHECK(fd >= 0, "创建追加测试的 memfd");
    if (fd < 0) return fail;

    CHECK_RET(syscall(SYS_fcntl, fd, F_SETFL, O_APPEND), 0, "为 memfd 设置 O_APPEND");
    long flags = syscall(SYS_fcntl, fd, F_GETFL, 0);
    CHECK(flags >= 0 && (flags & O_APPEND) != 0, "memfd 报告当前 O_APPEND");

    off_t offset = 0;
    CHECK_ERR(syscall(SYS_sendfile, fd, input, &offset, 1), EINVAL,
              "sendfile 拒绝带 O_APPEND 的 memfd");
    CHECK_RET(offset, 0, "sendfile 拒绝后保留输入偏移");
    CHECK_RET(lseek(fd, 0, SEEK_END), 0, "sendfile 拒绝后 memfd 长度不变");

    CHECK_RET(syscall(SYS_fcntl, fd, F_SETFL, 0), 0, "清除 memfd 的 O_APPEND");
    flags = syscall(SYS_fcntl, fd, F_GETFL, 0);
    CHECK(flags >= 0 && (flags & O_APPEND) == 0, "memfd 报告清除后的状态");
    CHECK_RET(lseek(fd, 0, SEEK_SET), 0, "回到 memfd 开头");
    offset = 0;
    CHECK_RET(syscall(SYS_sendfile, fd, input, &offset, 1), 1,
              "sendfile 接受清除 O_APPEND 的 memfd");

    CHECK_RET(syscall(SYS_fcntl, fd, F_SETFL, O_APPEND), 0, "重新设置 memfd 的 O_APPEND");
    CHECK_RET(lseek(fd, 0, SEEK_SET), 0, "追加写入前将 memfd 偏移归零");
    CHECK_RET(syscall(SYS_write, fd, "x", 1), 1, "memfd 追加写入成功");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 2, "memfd 追加写入推进到文件末尾");
    offset = 0;
    off_t dest_offset = 2;
    CHECK_ERR(syscall(SYS_copy_file_range, fd, &offset, fd, &dest_offset, 1, 0), EBADF,
              "copy_file_range 拒绝带 O_APPEND 的 memfd");

    int pipefds[2];
    int pipe_result = pipe2(pipefds, O_NONBLOCK);
    CHECK_RET(pipe_result, 0, "为 splice 创建非阻塞管道");
    if (pipe_result == 0) {
        CHECK_RET(write(pipefds[1], "p", 1), 1, "准备 splice 输入");
        CHECK_ERR(syscall(SYS_splice, pipefds[0], NULL, fd, NULL, 1, 0), EINVAL,
                  "splice 拒绝带 O_APPEND 的 memfd");
        char byte = 0;
        CHECK_RET(read(pipefds[0], &byte, 1), 1, "splice 拒绝后管道数据仍可读");
        CHECK(byte == 'p', "splice 拒绝后管道内容不变");
        close(pipefds[1]);
        close(pipefds[0]);
    }

    CHECK_RET(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_GROW), 0, "为 memfd 禁止扩容");
    CHECK_RET(lseek(fd, 0, SEEK_SET), 0, "封印后将 memfd 偏移归零");
    CHECK_ERR(syscall(SYS_write, fd, "y", 1), EPERM, "禁止扩容的 memfd 拒绝追加写入");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 0, "追加写入被拒绝后保留 memfd 偏移");

    close(fd);
    return fail;
}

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
    CHECK(info.si_code == CLD_EXITED && info.si_status == 0,
          "子命名空间隐藏外部属主，按角色解析本地属主");
    CHECK_RET(syscall(SYS_fcntl, fd, F_GETOWN, 0), child, "属主未回收时按父命名空间返回 PID");
    CHECK_RET(waitpid(child, NULL, 0), child, "回收子命名空间属主");
    CHECK_RET(syscall(SYS_fcntl, fd, F_GETOWN, 0), 0, "属主回收后返回 0");
}

static void check_fcntl_owner(void)
{
    int fd = open(TMPFILE, O_RDONLY);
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

    int independent = open(TMPFILE, O_RDONLY);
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

    int memfd = (int)syscall(SYS_memfd_create, "dup-fcntl-owner", 0);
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
}

int parts_dup_dup3_fcntl(void)
{
    int fail = 0;
    int fd;

    /* PART 1: 基本 dup */

    create_temp_file_with_data(TMPFILE, "hello");

    fd = openat(AT_FDCWD, TMPFILE, O_RDWR);
    CHECK(fd >= 0, "openat 创建文件成功");
    if (fd < 0) return 1;

    int fd2 = dup(fd);
    CHECK(fd2 >= 0, "dup 成功");
    CHECK(fd2 != fd, "dup 返回不同的 fd");

    lseek(fd2, 0, SEEK_SET);
    char buf[16] = {0};
    ssize_t n = read(fd2, buf, 5);
    CHECK_RET(n, 5, "通过 dup fd 读回完整数据");
    CHECK(memcmp(buf, "hello", 5) == 0, "dup fd 读回内容正确");

    close(fd2);

    /* PART 2: dup 后关闭原 fd */

    int fd_dup = dup(fd);
    CHECK(fd_dup >= 0, "dup(fd) for close-original test");

    CHECK_RET(close(fd), 0, "关闭原 fd");

    lseek(fd_dup, 0, SEEK_SET);
    char buf2[16] = {0};
    ssize_t n2 = read(fd_dup, buf2, 5);
    CHECK_RET(n2, 5, "原 fd 关闭后: dup fd 仍能读回完整数据");
    CHECK(memcmp(buf2, "hello", 5) == 0, "原 fd 关闭后: 内容正确");

    close(fd_dup);

    /* PART 3: dup3 到指定 fd 号 + O_CLOEXEC */

    fd = openat(AT_FDCWD, TMPFILE, O_RDWR);
    CHECK(fd >= 0, "重新打开文件");

    int fd3 = dup3(fd, 30, 0);
    CHECK_RET(fd3, 30, "dup3 指定 fd=30 返回精确匹配");

    lseek(fd3, 0, SEEK_SET);
    char buf3[16] = {0};
    ssize_t n3 = read(fd3, buf3, 5);
    CHECK_RET(n3, 5, "dup3 fd=30: 读回完整数据");
    CHECK(memcmp(buf3, "hello", 5) == 0, "dup3 fd=30: 内容正确");
    close(fd3);

    int fd4 = dup3(fd, 31, O_CLOEXEC);
    CHECK_RET(fd4, 31, "dup3 O_CLOEXEC 指定 fd=31");

    int fd_flags = fcntl(fd4, F_GETFD);
    CHECK(fd_flags >= 0, "fcntl F_GETFD 成功");
    CHECK((fd_flags & FD_CLOEXEC) != 0, "dup3 O_CLOEXEC: F_GETFD 确认 FD_CLOEXEC 已设置");
    close(fd4);

    /* PART 4: fcntl F_DUPFD */

    int fd5 = fcntl(fd, F_DUPFD, 50);
    CHECK(fd5 >= 0, "fcntl F_DUPFD(50) 返回有效 fd");
    CHECK(fd5 >= 50, "fcntl F_DUPFD(50): 返回 fd >= 50 (bug 检测)");
    if (fd5 >= 0) {
        lseek(fd5, 0, SEEK_SET);
        char buf5[16];
        ssize_t n5 = read(fd5, buf5, 5);
        CHECK_RET(n5, 5, "F_DUPFD fd: 读回完整数据");
        CHECK(memcmp(buf5, "hello", 5) == 0, "F_DUPFD fd: 内容正确");

        int fl5 = fcntl(fd5, F_GETFD);
        if (fl5 >= 0) {
            CHECK((fl5 & FD_CLOEXEC) == 0, "F_DUPFD: 新 fd 无 FD_CLOEXEC");
        }
        close(fd5);
    }

    /* PART 5: fcntl F_DUPFD_CLOEXEC */

    int fd6 = fcntl(fd, F_DUPFD_CLOEXEC, 0);
    CHECK(fd6 >= 0, "fcntl F_DUPFD_CLOEXEC(0) 成功");
    if (fd6 >= 0) {
        int fl6 = fcntl(fd6, F_GETFD);
        CHECK(fl6 >= 0, "F_DUPFD_CLOEXEC: F_GETFD 成功");
        CHECK((fl6 & FD_CLOEXEC) != 0, "F_DUPFD_CLOEXEC: FD_CLOEXEC 已设置");
        close(fd6);
    }

    /* PART 6: fcntl F_SETFD/F_GETFD 状态转移 */

    CHECK_RET(fcntl(fd, F_SETFD, FD_CLOEXEC), 0, "F_SETFD -> FD_CLOEXEC: 设置成功");
    CHECK((fcntl(fd, F_GETFD) & FD_CLOEXEC) != 0, "F_SETFD -> FD_CLOEXEC: F_GETFD 读回 == 1");

    CHECK_RET(fcntl(fd, F_SETFD, 0), 0, "F_SETFD -> 0: 清除 FD_CLOEXEC");
    CHECK((fcntl(fd, F_GETFD) & FD_CLOEXEC) == 0, "F_SETFD -> 0: F_GETFD 读回 == 0");

    /* PART 7: fcntl F_SETFL O_NONBLOCK */

    int pipefds[2];
    int pret = pipe(pipefds);
    CHECK_RET(pret, 0, "pipe 创建管道成功");

    if (pret == 0) {
        CHECK_RET(fcntl(pipefds[0], F_SETFL, O_NONBLOCK), 0, "F_SETFL -> O_NONBLOCK: 设置成功");

        int pfl = fcntl(pipefds[0], F_GETFL);
        CHECK(pfl >= 0, "F_GETFL 成功");
        CHECK((pfl & O_NONBLOCK) != 0, "F_GETFL 包含 O_NONBLOCK");

        char pbuf[4];
        errno = 0;
        CHECK_ERR(read(pipefds[0], pbuf, 1), EAGAIN, "O_NONBLOCK 空管道 read 返回 EAGAIN");

        close(pipefds[0]);
        close(pipefds[1]);
    }

    /* PART 8: fcntl F_SETFL O_APPEND */

    close(fd);
    create_temp_file_with_data(TMPFILE, "start");
    fd = openat(AT_FDCWD, TMPFILE, O_RDWR);
    CHECK(fd >= 0, "重新打开文件用于 O_APPEND 测试");

    CHECK_RET(fcntl(fd, F_SETFL, O_APPEND), 0, "F_SETFL -> O_APPEND: 设置成功");

    CHECK_ERR(syscall(SYS_sendfile, fd, -1, NULL, 1), EBADF,
              "sendfile 先拒绝无效输入 fd");
    CHECK_ERR(syscall(SYS_sendfile, fd, -1, (void *)1, 1), EFAULT,
              "sendfile 先读取用户偏移");

    int write_only_input = open(TMPFILE, O_WRONLY);
    CHECK(write_only_input >= 0, "打开只写 sendfile 输入文件");
    if (write_only_input >= 0) {
        CHECK_ERR(syscall(SYS_sendfile, fd, write_only_input, NULL, 1), EBADF,
                  "sendfile 先拒绝只写输入 fd");
        close(write_only_input);
    }

    int read_only_output = open(TMPFILE, O_RDONLY | O_APPEND);
    CHECK(read_only_output >= 0, "打开只读 sendfile 输出文件");
    if (read_only_output >= 0) {
        CHECK_ERR(syscall(SYS_sendfile, read_only_output, fd, NULL, 1), EBADF,
                  "sendfile 先拒绝只读输出 fd");
        close(read_only_output);
    }

    CHECK_RET(lseek(fd, 1, SEEK_SET), 1, "设置追加写入前的偏移");
    CHECK_RET(write(fd, "", 0), 0, "空追加写入成功");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 1, "空追加写入保留偏移");

    int input = openat(AT_FDCWD, TMPFILE, O_RDONLY);
    CHECK(input >= 0, "打开 sendfile 输入文件");
    if (input >= 0) {
        errno = 0;
        CHECK_ERR(sendfile(fd, input, NULL, 0), EINVAL,
                  "sendfile 拒绝通过 F_SETFL 启用的 O_APPEND");
        check_sendfile_offset_writeback(fd, input);
        fail += check_memfd_append(input);
        close(input);
    }

    fail += check_sendfile_to_fifo_with_append();

    CHECK_RET(write(fd, "_middle", 7), 7, "非空追加写入成功");
    off_t pos = lseek(fd, 0, SEEK_CUR);
    CHECK_RET(pos, 12, "O_APPEND: write 后 offset 在末尾");

    close(fd);

    /* PART 9: fcntl F_SETFL 清除标志 */

    fd = openat(AT_FDCWD, TMPFILE, O_RDWR | O_APPEND);
    CHECK(fd >= 0, "打开文件带 O_APPEND 标志");

    int fl_before = fcntl(fd, F_GETFL);
    CHECK(fl_before >= 0, "F_GETFL 获取标志成功");

    CHECK_RET(fcntl(fd, F_SETFL, 0), 0, "F_SETFL -> 0: 清除所有修改标志");

    int fl_after = fcntl(fd, F_GETFL);
    CHECK(fl_after >= 0, "清除后 F_GETFL 成功");
    CHECK((fl_after & O_APPEND) == 0, "O_APPEND 已被清除");

    input = openat(AT_FDCWD, TMPFILE, O_RDONLY);
    CHECK(input >= 0, "重新打开 sendfile 输入文件");
    if (input >= 0) {
        CHECK_RET(sendfile(fd, input, NULL, 0), 0,
                  "sendfile 接受已通过 F_SETFL 清除的 O_APPEND");
        close(input);
    }

    lseek(fd, 0, SEEK_SET);
    write(fd, "X", 1);
    lseek(fd, 0, SEEK_SET);
    char buf_append[16];
    read(fd, buf_append, 16);
    CHECK(buf_append[0] == 'X', "清除 O_APPEND 后: write 覆盖而非追加");

    close(fd);

    /* PART 10: fcntl F_GETFL 完整读回验证 */

    fd = openat(AT_FDCWD, TMPFILE, O_RDWR | O_APPEND | O_NONBLOCK);
    CHECK(fd >= 0, "打开文件带多个标志");

    int fl_complete = fcntl(fd, F_GETFL);
    CHECK(fl_complete >= 0, "F_GETFL 成功");
    CHECK((fl_complete & O_ACCMODE) == O_RDWR, "F_GETFL: O_RDWR 正确");
    CHECK((fl_complete & O_APPEND) != 0, "F_GETFL: O_APPEND 已设置");
    CHECK((fl_complete & O_NONBLOCK) != 0, "F_GETFL: O_NONBLOCK 已设置");

    close(fd);

    int directory = open("/tmp", O_RDONLY | O_DIRECTORY | O_APPEND);
    CHECK(directory >= 0, "以 O_APPEND 打开目录");
    if (directory >= 0) {
        int other = dup(directory);
        CHECK(other >= 0, "复制目录描述符");
        int flags = fcntl(directory, F_GETFL);
        CHECK(flags >= 0 && (flags & O_APPEND) != 0, "目录报告初始 O_APPEND");
        if (other >= 0) {
            CHECK_RET(fcntl(other, F_SETFL, 0), 0, "通过副本清除目录 O_APPEND");
            flags = fcntl(directory, F_GETFL);
            CHECK(flags >= 0 && (flags & O_APPEND) == 0, "目录报告清除后的状态");
            CHECK_RET(fcntl(directory, F_SETFL, O_APPEND), 0, "重新设置目录 O_APPEND");
            flags = fcntl(other, F_GETFL);
            CHECK(flags >= 0 && (flags & O_APPEND) != 0, "副本共享目录追加状态");
            close(other);
        }
        close(directory);
    }

    /* PART 18: fcntl F_GETFL 基础验证 */

    fd = openat(AT_FDCWD, TMPFILE, O_RDWR);
    CHECK(fd >= 0, "打开文件用于 F_GETFL 测试");

    int fl = fcntl(fd, F_GETFL);
    CHECK(fl >= 0, "fcntl F_GETFL 成功");
    CHECK((fl & O_ACCMODE) == O_RDWR, "F_GETFL: O_ACCMODE == O_RDWR(2)");

    close(fd);

    /* PART 19: 负向测试 */

    errno = 0;
    CHECK_ERR(dup(-1), EBADF, "dup(-1) -> EBADF");
    errno = 0;
    CHECK_ERR(dup(9999), EBADF, "dup(9999) -> EBADF");

    errno = 0;
    CHECK_ERR(dup3(5, 5, 0), EINVAL, "dup3(5,5,0) old==new -> EINVAL");

    errno = 0;
    int dup3_flags_ret = dup3(0, 40, 0xFF00);
    CHECK(dup3_flags_ret >= 0 || (dup3_flags_ret == -1 && errno == EINVAL),
          "dup3 未知 flags: 返回成功或 EINVAL 都接受");
    if (dup3_flags_ret >= 0) {
        close(dup3_flags_ret);
    }

    fd = openat(AT_FDCWD, TMPFILE, O_RDWR);
    if (fd >= 0) {
        errno = 0;
        CHECK_ERR(dup3(fd, -1, 0), EBADF, "dup3 newfd=-1 -> EBADF");
        close(fd);
    }

    errno = 0;
    CHECK_ERR(fcntl(-1, F_GETFD), EBADF, "fcntl(-1, F_GETFD) -> EBADF");

    fd = openat(AT_FDCWD, TMPFILE, O_RDWR);
    if (fd >= 0) {
        errno = 0;
        CHECK_ERR(fcntl(fd, F_DUPFD, -1), EINVAL, "fcntl F_DUPFD arg=-1 -> EINVAL");
        close(fd);
    }

    fd = openat(AT_FDCWD, TMPFILE, O_RDWR);
    if (fd >= 0) {
        errno = 0;
        CHECK_ERR(fcntl(fd, 0xABCD), EINVAL, "fcntl 不支持的 cmd -> EINVAL");
        close(fd);
    }

    check_fcntl_owner();
    unlink(TMPFILE);

    return fail;
}
