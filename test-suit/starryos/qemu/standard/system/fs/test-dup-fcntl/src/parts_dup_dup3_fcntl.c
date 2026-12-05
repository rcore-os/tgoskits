#include "test_framework.h"
#include "test_helpers.h"
#include <fcntl.h>
#include <sys/mman.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/resource.h>
#include <sys/sendfile.h>
#include <sys/syscall.h>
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

/* Linux rejects dup3/dup2 targets at or above the RLIMIT_NOFILE soft limit
 * with EBADF, while fcntl(F_DUPFD) distinguishes an out-of-range start
 * (EINVAL) from a full [start, limit) range (EMFILE). */
static int check_nofile_allocation_limits(void)
{
    int fail = 0;
    struct rlimit saved;

    CHECK_RET(getrlimit(RLIMIT_NOFILE, &saved), 0, "读取原 RLIMIT_NOFILE");
    if (fail) return fail;

    /* Only lower the soft limit; raising the hard limit back would require
     * CAP_SYS_RESOURCE and is irrelevant to the allocation checks. */
    struct rlimit lowered = saved;
    lowered.rlim_cur = 64;
    CHECK_RET(setrlimit(RLIMIT_NOFILE, &lowered), 0,
              "将 RLIMIT_NOFILE 软上限降到 64");
    if (fail) return fail;

    errno = 0;
    int beyond = syscall(SYS_dup3, 1, 1000, 0);
    int beyond_errno = errno;
    CHECK_ERR_SAVED(beyond, beyond_errno, EBADF, "dup3 目标超出软上限 -> EBADF");
    if (beyond >= 0) {
        close(beyond);
    } else {
        errno = 0;
        CHECK_ERR(fcntl(1000, F_GETFD), EBADF, "越界 dup3 未创建 fd 1000");
    }

    errno = 0;
    int beyond2 = dup2(1, 1000);
    int beyond2_errno = errno;
    CHECK_ERR_SAVED(beyond2, beyond2_errno, EBADF, "dup2 目标超出软上限 -> EBADF");
    if (beyond2 >= 0) close(beyond2);

    close(63);
    int boundary = syscall(SYS_dup3, 1, 63, O_CLOEXEC);
    CHECK_RET(boundary, 63, "dup3 目标等于软上限减一 -> 63");
    if (boundary >= 0) {
        int flags = fcntl(boundary, F_GETFD);
        CHECK(flags >= 0 && (flags & FD_CLOEXEC) != 0,
              "dup3 边界内目标带 FD_CLOEXEC");
        close(boundary);
    }

    errno = 0;
    CHECK_ERR(syscall(SYS_fcntl, 1, F_DUPFD, 64), EINVAL,
              "F_DUPFD 起点等于软上限 -> EINVAL");
    errno = 0;
    CHECK_ERR(syscall(SYS_fcntl, 1, F_DUPFD, 65), EINVAL,
              "F_DUPFD 起点大于软上限 -> EINVAL");
    errno = 0;
    CHECK_ERR(syscall(SYS_fcntl, 1, F_DUPFD_CLOEXEC, 64), EINVAL,
              "F_DUPFD_CLOEXEC 起点等于软上限 -> EINVAL");

    CHECK_RET(dup2(1, 63), 63, "占用软上限内最后一个描述符");
    errno = 0;
    int full = syscall(SYS_fcntl, 1, F_DUPFD, 63);
    int full_errno = errno;
    if (full >= 0) close(full);
    CHECK_ERR_SAVED(full, full_errno, EMFILE,
                    "F_DUPFD 起点在上限内且区间已满 -> EMFILE");
    close(63);

    CHECK_RET(setrlimit(RLIMIT_NOFILE, &saved), 0, "恢复原 RLIMIT_NOFILE");

    /* A soft limit above i32::MAX must not wrap the allocation range. */
    struct rlimit unbounded = saved;
    unbounded.rlim_cur = RLIM_INFINITY;
    unbounded.rlim_max = RLIM_INFINITY;
    errno = 0;
    if (setrlimit(RLIMIT_NOFILE, &unbounded) == 0) {
        errno = 0;
        int dupfd = syscall(SYS_fcntl, 1, F_DUPFD, 0);
        int dupfd_errno = errno;
        if (dupfd >= 0) close(dupfd);
        if (dupfd < 0) errno = dupfd_errno;
        CHECK(dupfd >= 0, "超大 RLIMIT_NOFILE 下 F_DUPFD(0) 仍能分配");
        CHECK_RET(setrlimit(RLIMIT_NOFILE, &saved), 0, "恢复原 RLIMIT_NOFILE");
    } else {
        TEST_SKIP("无法提升硬上限，跳过超大 RLIMIT_NOFILE 检查");
    }
    return fail;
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
    CHECK_RET(write(fd, "X", 1), 1, "清除 O_APPEND 后写入 1 字节");
    lseek(fd, 0, SEEK_SET);
    char buf_append[16];
    CHECK(read(fd, buf_append, 16) > 0, "清除 O_APPEND 后读回内容");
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

    /* PART 20: RLIMIT_NOFILE 分配边界 */

    fail += check_nofile_allocation_limits();

    unlink(TMPFILE);

    return fail;
}
