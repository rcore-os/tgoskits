/*
 * Linux pwrite64/pwritev2/preadv2 ABI regression: O_APPEND behavior for
 * positioned writes, RWF_APPEND/RWF_NOAPPEND, and validation ordering.
 *
 * All calls go through syscall() to bypass libc wrappers. Expected results
 * follow Linux >= 6.9 (fs/read_write.c): pwrite64 and positioned pwritev2
 * append when the description has O_APPEND, RWF_NOAPPEND restores the given
 * offset, RWF_APPEND forces an append, and positioned writes never move the
 * file position. Two independent open descriptions cover per-description
 * O_APPEND state; memfd seals cover F_SEAL_WRITE/F_SEAL_GROW and zero-length
 * writes.
 */

#define _GNU_SOURCE

#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>

#ifndef RWF_HIPRI
#define RWF_HIPRI 0x01
#endif
#ifndef RWF_DSYNC
#define RWF_DSYNC 0x02
#endif
#ifndef RWF_SYNC
#define RWF_SYNC 0x04
#endif
#ifndef RWF_NOWAIT
#define RWF_NOWAIT 0x08
#endif
#ifndef RWF_APPEND
#define RWF_APPEND 0x10
#endif
#ifndef RWF_NOAPPEND
#define RWF_NOAPPEND 0x20
#endif

#ifndef F_SEAL_SEAL
#define F_SEAL_SEAL 0x0001
#define F_SEAL_SHRINK 0x0002
#define F_SEAL_GROW 0x0004
#define F_SEAL_WRITE 0x0008
#endif

#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 0x0002
#endif

static long do_pwrite64(int fd, const void *buf, size_t len, off_t off)
{
    return syscall(SYS_pwrite64, fd, buf, len, off);
}

static long do_pread64(int fd, void *buf, size_t len, off_t off)
{
    return syscall(SYS_pread64, fd, buf, len, off);
}

/* Kernel ABI: SYSCALL_DEFINE6(pwritev2, fd, vec, vlen, pos_l, pos_h, flags). */
static long do_pwritev2(int fd, const struct iovec *iov, int cnt, off_t off,
                        unsigned flags)
{
    return syscall(SYS_pwritev2, fd, iov, cnt, (long)off, 0, flags);
}

static long do_preadv2(int fd, const struct iovec *iov, int cnt, off_t off,
                       unsigned flags)
{
    return syscall(SYS_preadv2, fd, iov, cnt, (long)off, 0, flags);
}

static struct iovec iov_of(const char *s, size_t len)
{
    struct iovec iov;
    iov.iov_base = (void *)s;
    iov.iov_len = (size_t)len;
    return iov;
}

static struct iovec iov_str(const char *s)
{
    return iov_of(s, strlen(s));
}

static off_t file_size_of(int fd)
{
    struct stat st;
    if (fstat(fd, &st) != 0)
        return -1;
    return st.st_size;
}

static void check_content(int fd, const char *expect, const char *msg)
{
    char got[64];
    memset(got, 0, sizeof(got));
    ssize_t n = do_pread64(fd, got, sizeof(got) - 1, 0);
    CHECK(n == (ssize_t)strlen(expect) && strcmp(got, expect) == 0, msg);
}

static int make_memfd(const char *name)
{
    return (int)syscall(SYS_memfd_create, name, MFD_ALLOW_SEALING);
}

static void test_pwrite64_append_fcntl(void)
{
    char tmpl[] = "/tmp/test-pw-app-XXXXXX";
    int fd = mkstemp(tmpl);
    CHECK(fd >= 0, "mkstemp 创建 pwrite64 追加测试文件");
    if (fd < 0)
        return;

    CHECK_RET(do_pwrite64(fd, "AAAA", 4, 0), 4, "pwrite64 偏移 0 写入 4 字节");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 0, "pwrite64 后 SEEK_CUR 保持 0");
    CHECK(file_size_of(fd) == 4, "pwrite64 后文件大小为 4");

    int fl = fcntl(fd, F_GETFL);
    CHECK_RET(fcntl(fd, F_SETFL, fl | O_APPEND), 0, "fcntl F_SETFL 置 O_APPEND");

    /* Linux: O_APPEND 使 pwrite64 忽略偏移并追加到 EOF。 */
    CHECK_RET(do_pwrite64(fd, "BB", 2, 0), 2, "O_APPEND pwrite64 偏移 0 追加");
    CHECK_RET(do_pwrite64(fd, "CC", 2, 1), 2, "O_APPEND pwrite64 偏移 1 追加");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 0, "O_APPEND pwrite64 后 SEEK_CUR 仍为 0");
    check_content(fd, "AAAABBCC", "O_APPEND pwrite64 追加后内容");
    CHECK(file_size_of(fd) == 8, "O_APPEND pwrite64 追加后大小为 8");

    CHECK_RET(do_pwrite64(fd, "X", 0, 0), 0, "O_APPEND pwrite64 零字节返回 0");
    CHECK(file_size_of(fd) == 8, "零字节 pwrite64 不改变大小");

    CHECK_RET(fcntl(fd, F_SETFL, fl), 0, "fcntl 清除 O_APPEND");
    CHECK_RET(do_pwrite64(fd, "XY", 2, 0), 2, "无 O_APPEND pwrite64 写回偏移 0");
    check_content(fd, "XYAABBCC", "无 O_APPEND pwrite64 覆盖偏移 0");

    close(fd);
    unlink(tmpl);
}

static void test_pwrite64_append_at_open(void)
{
    char tmpl[] = "/tmp/test-pw-open-XXXXXX";
    int fd = mkstemp(tmpl);
    CHECK(fd >= 0, "mkstemp 创建 open-time O_APPEND 测试文件");
    if (fd < 0)
        return;
    close(fd);

    fd = open(tmpl, O_RDWR | O_APPEND);
    CHECK(fd >= 0, "以 O_RDWR|O_APPEND 重新打开");
    if (fd < 0) {
        unlink(tmpl);
        return;
    }

    CHECK_RET(do_pwrite64(fd, "AB", 2, 0), 2, "open O_APPEND pwrite64 追加");
    CHECK_RET(do_pwrite64(fd, "CD", 2, 0), 2, "open O_APPEND pwrite64 再次追加");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 0, "open O_APPEND pwrite64 后 SEEK_CUR 为 0");
    check_content(fd, "ABCD", "open O_APPEND pwrite64 内容");

    close(fd);
    unlink(tmpl);
}

static void test_pwritev2_positioned_append(void)
{
    char tmpl[] = "/tmp/test-pwv2-pos-XXXXXX";
    int fd = mkstemp(tmpl);
    CHECK(fd >= 0, "mkstemp 创建 pwritev2 定位测试文件");
    if (fd < 0)
        return;

    CHECK_RET(do_pwrite64(fd, "AAAA", 4, 0), 4, "pwritev2 定位测试写入基数据");
    int fl = fcntl(fd, F_GETFL);
    CHECK_RET(fcntl(fd, F_SETFL, fl | O_APPEND), 0, "pwritev2 定位测试置 O_APPEND");

    struct iovec iov = iov_str("BB");
    /* offset >= 0 且 O_APPEND：与 pwrite64 一样追加。 */
    CHECK_RET(do_pwritev2(fd, &iov, 1, 0, 0), 2, "O_APPEND pwritev2 偏移 0 追加");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 0, "O_APPEND pwritev2 后 SEEK_CUR 为 0");
    check_content(fd, "AAAABB", "O_APPEND pwritev2 追加后内容");

    iov = iov_str("CC");
    CHECK_RET(do_pwritev2(fd, &iov, 1, 0, RWF_NOAPPEND), 2,
              "RWF_NOAPPEND pwritev2 写回偏移 0");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 0, "RWF_NOAPPEND pwritev2 后 SEEK_CUR 为 0");
    check_content(fd, "CCAABB", "RWF_NOAPPEND pwritev2 覆盖偏移 0");

    iov = iov_str("D");
    CHECK_RET(do_pwritev2(fd, &iov, 1, 1, RWF_NOAPPEND), 1,
              "RWF_NOAPPEND pwritev2 偏移 1");
    check_content(fd, "CDAABB", "RWF_NOAPPEND pwritev2 偏移 1 后内容");

    CHECK_RET(fcntl(fd, F_SETFL, fl), 0, "pwritev2 定位测试清除 O_APPEND");
    iov = iov_str("EE");
    CHECK_RET(do_pwritev2(fd, &iov, 1, 0, RWF_APPEND), 2,
              "无 O_APPEND 时 RWF_APPEND pwritev2 追加");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 0, "RWF_APPEND pwritev2 后 SEEK_CUR 为 0");
    check_content(fd, "CDAABBEE", "RWF_APPEND pwritev2 追加后内容");

    close(fd);
    unlink(tmpl);
}

static void test_pwritev2_stream_offset(void)
{
    char tmpl[] = "/tmp/test-pwv2-neg-XXXXXX";
    int fd = mkstemp(tmpl);
    CHECK(fd >= 0, "mkstemp 创建 pwritev2 offset=-1 测试文件");
    if (fd < 0)
        return;

    CHECK_RET(write(fd, "AAAA", 4), 4, "pwritev2 offset=-1 测试写入基数据");
    CHECK_RET(lseek(fd, 2, SEEK_SET), 2, "pwritev2 offset=-1 测试 lseek 到 2");

    struct iovec iov = iov_str("BB");
    CHECK_RET(do_pwritev2(fd, &iov, 1, -1, 0), 2,
              "pwritev2 offset=-1 在当前偏移写入");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 4, "pwritev2 offset=-1 后 SEEK_CUR 前进");
    check_content(fd, "AABB", "pwritev2 offset=-1 内容");

    iov = iov_str("CC");
    CHECK_RET(do_pwritev2(fd, &iov, 1, -1, RWF_APPEND), 2,
              "pwritev2 offset=-1 RWF_APPEND 追加");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 6, "RWF_APPEND 追加后 SEEK_CUR 为新 EOF");
    check_content(fd, "AABBCC", "RWF_APPEND 追加后内容");

    CHECK_RET(lseek(fd, 0, SEEK_SET), 0, "pwritev2 offset=-1 测试 lseek 到 0");
    int fl = fcntl(fd, F_GETFL);
    CHECK_RET(fcntl(fd, F_SETFL, fl | O_APPEND), 0, "pwritev2 offset=-1 测试置 O_APPEND");
    iov = iov_str("DD");
    CHECK_RET(do_pwritev2(fd, &iov, 1, -1, 0), 2,
              "O_APPEND pwritev2 offset=-1 追加");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 8, "O_APPEND pwritev2 offset=-1 后 SEEK_CUR 为新 EOF");
    check_content(fd, "AABBCCDD", "O_APPEND pwritev2 offset=-1 内容");

    CHECK_RET(lseek(fd, 2, SEEK_SET), 2, "pwritev2 offset=-1 测试 lseek 到 2");
    iov = iov_str("EE");
    CHECK_RET(do_pwritev2(fd, &iov, 1, -1, RWF_NOAPPEND), 2,
              "RWF_NOAPPEND pwritev2 offset=-1 写回当前偏移");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 4, "RWF_NOAPPEND offset=-1 后 SEEK_CUR 前进");
    check_content(fd, "AAEECCDD", "RWF_NOAPPEND pwritev2 offset=-1 内容");

    /* 空 iov 的 offset=-1 写返回 0 且不移动位置。 */
    struct iovec empty = iov_of("ZZ", 0);
    CHECK_RET(do_pwritev2(fd, &empty, 1, -1, RWF_APPEND), 0,
              "空 iov pwritev2 offset=-1 返回 0");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 4, "空 iov pwritev2 offset=-1 不移动 SEEK_CUR");

    close(fd);
    unlink(tmpl);
}

static void test_preadv2_flags(void)
{
    char tmpl[] = "/tmp/test-preadv2-XXXXXX";
    int fd = mkstemp(tmpl);
    CHECK(fd >= 0, "mkstemp 创建 preadv2 测试文件");
    if (fd < 0)
        return;

    CHECK_RET(write(fd, "HELLO", 5), 5, "preadv2 测试写入基数据");
    CHECK_RET(lseek(fd, 0, SEEK_SET), 0, "preadv2 测试 lseek 到 0");

    char buf[16];
    struct iovec iov = iov_of(buf, sizeof(buf));
    errno = 0;
    memset(buf, 0, sizeof(buf));
    CHECK(do_preadv2(fd, &iov, 1, 0, RWF_NOAPPEND) == 5 &&
              memcmp(buf, "HELLO", 5) == 0,
          "preadv2 接受 RWF_NOAPPEND 且正常读取");
    memset(buf, 0, sizeof(buf));
    CHECK(do_preadv2(fd, &iov, 1, 0, RWF_APPEND) == 5 &&
              memcmp(buf, "HELLO", 5) == 0,
          "preadv2 接受 RWF_APPEND 且正常读取");
    memset(buf, 0, sizeof(buf));
    CHECK(do_preadv2(fd, &iov, 1, 0, RWF_HIPRI | RWF_DSYNC | RWF_SYNC) == 5 &&
              memcmp(buf, "HELLO", 5) == 0,
          "preadv2 接受 RWF_HIPRI|RWF_DSYNC|RWF_SYNC");
    CHECK_ERR(do_preadv2(fd, &iov, 1, 0, 0x80000000U), EOPNOTSUPP,
              "preadv2 未知标志返回 EOPNOTSUPP");
    CHECK_ERR(do_preadv2(fd, &iov, 1, 0, RWF_NOWAIT), EOPNOTSUPP,
              "preadv2 RWF_NOWAIT 返回 EOPNOTSUPP");
    CHECK_ERR(do_preadv2(fd, &iov, 1, 0, RWF_APPEND | RWF_NOAPPEND), EINVAL,
              "preadv2 RWF_APPEND|RWF_NOAPPEND 返回 EINVAL");

    CHECK_RET(lseek(fd, 1, SEEK_SET), 1, "preadv2 offset=-1 测试 lseek 到 1");
    memset(buf, 0, sizeof(buf));
    CHECK(do_preadv2(fd, &iov, 1, -1, RWF_NOAPPEND) == 4 &&
              memcmp(buf, "ELLO", 4) == 0,
          "preadv2 offset=-1 RWF_NOAPPEND 按当前偏移读取");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), 5, "preadv2 offset=-1 后 SEEK_CUR 前进");

    close(fd);
    unlink(tmpl);
}

static void test_error_ordering_pwritev2(void)
{
    char tmpl[] = "/tmp/test-pwv2-err-XXXXXX";
    int fd = mkstemp(tmpl);
    CHECK(fd >= 0, "mkstemp 创建 pwritev2 错误序测试文件");
    if (fd < 0)
        return;

    struct iovec iov = iov_str("BB");

    /* offset < -1 在任何 fd 检查之前返回 EINVAL。 */
    CHECK_ERR(do_pwritev2(-1, &iov, 1, -2, 0), EINVAL,
              "pwritev2 offset=-2 坏 fd 返回 EINVAL");
    CHECK_ERR(do_pwritev2(fd, &iov, 1, -2, 0x80000000U), EINVAL,
              "pwritev2 offset=-2 未知标志返回 EINVAL");
    /* 合法 offset 时先解析 fd。 */
    CHECK_ERR(do_pwritev2(-1, &iov, 1, 0, 0x80000000U), EBADF,
              "pwritev2 坏 fd 未知标志返回 EBADF");
    /* iovcnt 检查先于标志检查。 */
    CHECK_ERR(do_pwritev2(fd, &iov, 2000, 0, 0), EINVAL,
              "pwritev2 iovcnt=2000 返回 EINVAL");
    CHECK_ERR(do_pwritev2(fd, &iov, 2000, 0, 0x80000000U), EINVAL,
              "pwritev2 iovcnt=2000 未知标志返回 EINVAL");
    CHECK_ERR(do_pwritev2(fd, &iov, 1, 0, 0x80000000U), EOPNOTSUPP,
              "pwritev2 未知标志返回 EOPNOTSUPP");

    /* 管道：定位写返回 ESPIPE（先于标志检查），offset=-1 走 writev。 */
    int p[2];
    CHECK_RET(pipe(p), 0, "创建 pwritev2 错误序测试管道");
    CHECK_ERR(do_pwritev2(p[1], &iov, 1, 0, 0x80000000U), ESPIPE,
              "pwritev2 管道定位写未知标志返回 ESPIPE");
    CHECK_ERR(do_pwritev2(p[1], &iov, 1, 0, 0), ESPIPE,
              "pwritev2 管道定位写返回 ESPIPE");
    CHECK_RET(do_pwritev2(p[1], &iov, 1, -1, 0), 2,
              "pwritev2 管道 offset=-1 正常写入");
    CHECK_ERR(do_pwritev2(p[0], &iov, 1, -1, 0), EBADF,
              "pwritev2 管道读端 offset=-1 返回 EBADF");
    CHECK_ERR(do_pwritev2(p[0], &iov, 1, 0, 0), ESPIPE,
              "pwritev2 管道读端定位写返回 ESPIPE");
    /* RWF_APPEND|RWF_NOAPPEND 组合返回 EINVAL。 */
    CHECK_ERR(do_pwritev2(fd, &iov, 1, 0, RWF_APPEND | RWF_NOAPPEND), EINVAL,
              "pwritev2 RWF_APPEND|RWF_NOAPPEND 返回 EINVAL");

    /* O_PATH 与只读 fd 返回 EBADF。 */
    int op = open("/tmp", O_PATH | O_DIRECTORY);
    CHECK(op >= 0, "打开 /tmp O_PATH");
    if (op >= 0) {
        CHECK_ERR(do_pwritev2(op, &iov, 1, 0, 0), EBADF,
                  "pwritev2 O_PATH 返回 EBADF");
        close(op);
    }
    int ro = open(tmpl, O_RDONLY);
    CHECK(ro >= 0, "打开只读 fd");
    if (ro >= 0) {
        CHECK_ERR(do_pwritev2(ro, &iov, 1, 0, 0), EBADF,
                  "pwritev2 只读 fd 返回 EBADF");
        CHECK_ERR(do_pwritev2(ro, &iov, 1, -1, 0), EBADF,
                  "pwritev2 只读 fd offset=-1 返回 EBADF");
        close(ro);
    }

    close(p[0]);
    close(p[1]);
    close(fd);
    unlink(tmpl);
}

static void test_error_ordering_preadv2(void)
{
    char tmpl[] = "/tmp/test-preadv2-err-XXXXXX";
    int fd = mkstemp(tmpl);
    CHECK(fd >= 0, "mkstemp 创建 preadv2 错误序测试文件");
    if (fd < 0)
        return;
    CHECK_RET(write(fd, "AB", 2), 2, "preadv2 错误序测试写入数据");

    char buf[8];
    struct iovec iov = iov_of(buf, sizeof(buf));

    CHECK_ERR(do_preadv2(fd, &iov, 1, -2, 0), EINVAL,
              "preadv2 offset=-2 返回 EINVAL");
    CHECK_ERR(do_preadv2(fd, &iov, 1, -2, 0x80000000U), EINVAL,
              "preadv2 offset=-2 未知标志返回 EINVAL");
    CHECK_ERR(do_preadv2(-1, &iov, 1, 0, 0x80000000U), EBADF,
              "preadv2 坏 fd 未知标志返回 EBADF");
    CHECK_ERR(do_preadv2(fd, &iov, 1, 0, 0x80000000U), EOPNOTSUPP,
              "preadv2 未知标志返回 EOPNOTSUPP");

    int p[2];
    CHECK_RET(pipe(p), 0, "创建 preadv2 错误序测试管道");
    CHECK_RET(write(p[1], "XY", 2), 2, "preadv2 错误序测试向管道写数据");
    CHECK_ERR(do_preadv2(p[0], &iov, 1, 0, 0x80000000U), ESPIPE,
              "preadv2 管道定位读未知标志返回 ESPIPE");
    CHECK_ERR(do_preadv2(p[0], &iov, 1, 0, 0), ESPIPE,
              "preadv2 管道定位读返回 ESPIPE");
    CHECK_ERR(do_preadv2(p[1], &iov, 1, -1, 0), EBADF,
              "preadv2 管道写端 offset=-1 返回 EBADF");
    CHECK_RET(do_preadv2(p[0], &iov, 1, -1, 0), 2,
              "preadv2 管道 offset=-1 正常读取");

    close(p[0]);
    close(p[1]);
    close(fd);
    unlink(tmpl);
}

static void test_error_ordering_pwrite64(void)
{
    char tmpl[] = "/tmp/test-pw64-err-XXXXXX";
    int fd = mkstemp(tmpl);
    CHECK(fd >= 0, "mkstemp 创建 pwrite64 错误序测试文件");
    if (fd < 0)
        return;

    char buf[4] = {'B', 'B', 'B', 'B'};

    /* Linux 先校验 offset：负数 offset 在描述符检查之前返回 EINVAL。 */
    CHECK_ERR(do_pwrite64(-1, buf, 4, -1), EINVAL,
              "pwrite64 坏 fd offset=-1 返回 EINVAL");
    CHECK_ERR(do_pwrite64(-1, buf, 4, 0), EBADF,
              "pwrite64 坏 fd 返回 EBADF");

    int p[2];
    CHECK_RET(pipe(p), 0, "创建 pwrite64 错误序测试管道");
    CHECK_ERR(do_pwrite64(p[1], buf, 4, -1), EINVAL,
              "pwrite64 管道 offset=-1 返回 EINVAL");
    CHECK_ERR(do_pwrite64(p[1], buf, 4, 0), ESPIPE,
              "pwrite64 管道返回 ESPIPE");
    close(p[0]);
    close(p[1]);

    int op = open("/tmp", O_PATH | O_DIRECTORY);
    CHECK(op >= 0, "pwrite64 错误序测试打开 O_PATH");
    if (op >= 0) {
        CHECK_ERR(do_pwrite64(op, buf, 4, 0), EBADF,
                  "pwrite64 O_PATH 返回 EBADF");
        close(op);
    }

    int ro = open(tmpl, O_RDONLY);
    CHECK(ro >= 0, "pwrite64 错误序测试打开只读 fd");
    if (ro >= 0) {
        CHECK_ERR(do_pwrite64(ro, buf, 4, -1), EINVAL,
                  "pwrite64 只读 fd offset=-1 返回 EINVAL");
        CHECK_ERR(do_pwrite64(ro, buf, 4, 0), EBADF,
                  "pwrite64 只读 fd 返回 EBADF");
        close(ro);
    }

    CHECK_ERR(do_pwrite64(fd, buf, 4, -1), EINVAL,
              "pwrite64 普通文件 offset=-1 返回 EINVAL");

    /* pread64 同序：负数 offset 先于描述符检查返回 EINVAL。 */
    CHECK_ERR(do_pread64(-1, buf, 4, -1), EINVAL,
              "pread64 坏 fd offset=-1 返回 EINVAL");
    CHECK_RET(pipe(p), 0, "pread64 错误序测试重建管道");
    CHECK_ERR(do_pread64(p[0], buf, 4, -1), EINVAL,
              "pread64 管道 offset=-1 返回 EINVAL");
    close(p[0]);
    close(p[1]);
    CHECK_ERR(do_pread64(fd, buf, 4, -1), EINVAL,
              "pread64 普通文件 offset=-1 返回 EINVAL");

    close(fd);
    unlink(tmpl);
}

static void test_memfd_append(void)
{
    int mfd = make_memfd("pwtest");
    CHECK(mfd >= 0, "memfd_create 创建 pwrite 追加测试 memfd");
    if (mfd < 0)
        return;

    CHECK_RET(do_pwrite64(mfd, "AAAA", 4, 0), 4, "memfd pwrite64 写入 4 字节");
    CHECK_RET(lseek(mfd, 0, SEEK_CUR), 0, "memfd pwrite64 后 SEEK_CUR 为 0");

    int fl = fcntl(mfd, F_GETFL);
    CHECK_RET(fcntl(mfd, F_SETFL, fl | O_APPEND), 0, "memfd 置 O_APPEND");
    CHECK_RET(do_pwrite64(mfd, "BB", 2, 0), 2, "memfd O_APPEND pwrite64 追加");
    CHECK(file_size_of(mfd) == 6, "memfd O_APPEND pwrite64 后大小为 6");
    check_content(mfd, "AAAABB", "memfd O_APPEND pwrite64 内容");
    CHECK_RET(lseek(mfd, 0, SEEK_CUR), 0, "memfd O_APPEND pwrite64 后 SEEK_CUR 为 0");

    struct iovec iov = iov_str("CC");
    CHECK_RET(do_pwritev2(mfd, &iov, 1, 0, 0), 2, "memfd O_APPEND pwritev2 追加");
    check_content(mfd, "AAAABBCC", "memfd O_APPEND pwritev2 内容");
    iov = iov_str("DD");
    CHECK_RET(do_pwritev2(mfd, &iov, 1, 0, RWF_NOAPPEND), 2,
              "memfd RWF_NOAPPEND pwritev2 写回偏移 0");
    check_content(mfd, "DDAABBCC", "memfd RWF_NOAPPEND pwritev2 内容");

    CHECK_RET(lseek(mfd, 1, SEEK_SET), 1, "memfd pwritev2 offset=-1 测试 lseek 到 1");
    iov = iov_str("EE");
    CHECK_RET(do_pwritev2(mfd, &iov, 1, -1, RWF_NOAPPEND), 2,
              "memfd RWF_NOAPPEND pwritev2 offset=-1 写回当前位置");
    CHECK_RET(lseek(mfd, 0, SEEK_CUR), 3, "memfd RWF_NOAPPEND offset=-1 后 SEEK_CUR 为 3");
    check_content(mfd, "DEEABBCC", "memfd RWF_NOAPPEND offset=-1 内容");

    CHECK_RET(lseek(mfd, 0, SEEK_SET), 0, "memfd offset=-1 追加测试 lseek 到 0");
    iov = iov_str("FF");
    CHECK_RET(do_pwritev2(mfd, &iov, 1, -1, 0), 2, "memfd O_APPEND pwritev2 offset=-1 追加");
    CHECK_RET(lseek(mfd, 0, SEEK_CUR), 10, "memfd 追加后 SEEK_CUR 为新 EOF");
    check_content(mfd, "DEEABBCCFF", "memfd O_APPEND pwritev2 offset=-1 内容");

    close(mfd);
}

static void test_memfd_seals(void)
{
    /* F_SEAL_WRITE：拒绝一切非空写，零字节写成功。 */
    int mfd = make_memfd("pwsealw");
    CHECK(mfd >= 0, "memfd_create 创建 F_SEAL_WRITE 测试 memfd");
    if (mfd >= 0) {
        CHECK_RET(write(mfd, "AAAA", 4), 4, "F_SEAL_WRITE 测试 memfd 写入数据");
        CHECK_RET(fcntl(mfd, F_ADD_SEALS, F_SEAL_WRITE), 0,
                  "memfd 添加 F_SEAL_WRITE");
        CHECK_ERR(do_pwrite64(mfd, "B", 1, 0), EPERM,
                  "F_SEAL_WRITE memfd pwrite64 返回 EPERM");
        CHECK_RET(do_pwrite64(mfd, "B", 0, 0), 0,
                  "F_SEAL_WRITE memfd pwrite64 零字节返回 0");
        struct iovec iov = iov_str("B");
        CHECK_ERR(do_pwritev2(mfd, &iov, 1, 0, 0), EPERM,
                  "F_SEAL_WRITE memfd pwritev2 返回 EPERM");
        CHECK_ERR(do_pwritev2(mfd, &iov, 1, -1, 0), EPERM,
                  "F_SEAL_WRITE memfd pwritev2 offset=-1 返回 EPERM");
        CHECK_ERR(do_pwritev2(mfd, &iov, 1, 0, RWF_NOAPPEND), EPERM,
                  "F_SEAL_WRITE memfd RWF_NOAPPEND pwritev2 返回 EPERM");
        struct iovec empty = iov_of("Z", 0);
        CHECK_RET(do_pwritev2(mfd, &empty, 1, 0, 0), 0,
                  "F_SEAL_WRITE memfd 空 iov pwritev2 返回 0");
        CHECK_RET(do_pwritev2(mfd, &empty, 1, -1, RWF_APPEND), 0,
                  "F_SEAL_WRITE memfd 空 iov offset=-1 pwritev2 返回 0");
        close(mfd);
    }

    /* F_SEAL_GROW：追加被拒（EPERM），RWF_NOAPPEND 允许文件内写入。 */
    int gfd = make_memfd("pwsealg");
    CHECK(gfd >= 0, "memfd_create 创建 F_SEAL_GROW 测试 memfd");
    if (gfd >= 0) {
        CHECK_RET(do_pwrite64(gfd, "AAAA", 4, 0), 4, "F_SEAL_GROW 测试 memfd 写入数据");
        CHECK_RET(fcntl(gfd, F_ADD_SEALS, F_SEAL_GROW), 0,
                  "memfd 添加 F_SEAL_GROW");
        CHECK_ERR(do_pwrite64(gfd, "B", 1, 4), EPERM,
                  "F_SEAL_GROW memfd EOF 处 pwrite64 返回 EPERM");
        CHECK_RET(do_pwrite64(gfd, "B", 1, 2), 1,
                  "F_SEAL_GROW memfd 文件内 pwrite64 成功");
        check_content(gfd, "AABA", "F_SEAL_GROW memfd 文件内 pwrite64 后内容");
        CHECK_RET(do_pwrite64(gfd, "B", 0, 0), 0,
                  "F_SEAL_GROW memfd pwrite64 零字节返回 0");

        int fl = fcntl(gfd, F_GETFL);
        CHECK_RET(fcntl(gfd, F_SETFL, fl | O_APPEND), 0,
                  "F_SEAL_GROW 测试 memfd 置 O_APPEND");
        CHECK_ERR(do_pwrite64(gfd, "B", 1, 0), EPERM,
                  "F_SEAL_GROW memfd O_APPEND pwrite64 返回 EPERM");
        CHECK_RET(do_pwrite64(gfd, "B", 0, 0), 0,
                  "F_SEAL_GROW memfd O_APPEND 零字节 pwrite64 返回 0");
        struct iovec iov = iov_str("B");
        CHECK_ERR(do_pwritev2(gfd, &iov, 1, 0, 0), EPERM,
                  "F_SEAL_GROW memfd O_APPEND pwritev2 返回 EPERM");
        iov = iov_str("C");
        CHECK_RET(do_pwritev2(gfd, &iov, 1, 0, RWF_NOAPPEND), 1,
                  "F_SEAL_GROW memfd RWF_NOAPPEND pwritev2 文件内写入成功");
        CHECK_RET(lseek(gfd, 0, SEEK_CUR), 0,
                  "F_SEAL_GROW RWF_NOAPPEND pwritev2 定位写后 SEEK_CUR 为 0");
        CHECK(file_size_of(gfd) == 4, "F_SEAL_GROW RWF_NOAPPEND pwritev2 后大小不变");
        check_content(gfd, "CABA", "F_SEAL_GROW RWF_NOAPPEND pwritev2 后内容");

        CHECK_RET(lseek(gfd, 0, SEEK_SET), 0, "F_SEAL_GROW offset=-1 测试 lseek 到 0");
        iov = iov_str("B");
        CHECK_ERR(do_pwritev2(gfd, &iov, 1, -1, 0), EPERM,
                  "F_SEAL_GROW memfd O_APPEND pwritev2 offset=-1 返回 EPERM");
        iov = iov_str("D");
        CHECK_RET(do_pwritev2(gfd, &iov, 1, -1, RWF_NOAPPEND), 1,
                  "F_SEAL_GROW memfd RWF_NOAPPEND pwritev2 offset=-1 写入成功");
        CHECK_RET(lseek(gfd, 0, SEEK_CUR), 1, "F_SEAL_GROW offset=-1 写入后 SEEK_CUR 为 1");
        check_content(gfd, "DABA", "F_SEAL_GROW RWF_NOAPPEND offset=-1 后内容");

        /* 零字节 pwritev2（含 offset=-1 RWF_APPEND）在密封检查前返回 0。 */
        struct iovec empty = iov_of("Z", 0);
        CHECK_RET(do_pwritev2(gfd, &empty, 1, -1, RWF_APPEND), 0,
                  "F_SEAL_GROW memfd 空 iov offset=-1 RWF_APPEND pwritev2 返回 0");
        CHECK_RET(lseek(gfd, 0, SEEK_CUR), 1, "空 iov offset=-1 写入后 SEEK_CUR 仍为 1");

        /* 清除 O_APPEND 后，RWF_APPEND 强制追加仍因 F_SEAL_GROW 返回 EPERM，
         * 且不改变 SEEK_CUR 与文件内容。 */
        CHECK_RET(fcntl(gfd, F_SETFL, fl), 0, "F_SEAL_GROW 测试 memfd 清除 O_APPEND");
        iov = iov_str("E");
        CHECK_ERR(do_pwritev2(gfd, &iov, 1, -1, RWF_APPEND), EPERM,
                  "F_SEAL_GROW memfd 无 O_APPEND 时 RWF_APPEND offset=-1 返回 EPERM");
        CHECK_RET(lseek(gfd, 0, SEEK_CUR), 1, "RWF_APPEND offset=-1 失败后 SEEK_CUR 仍为 1");
        check_content(gfd, "DABA", "RWF_APPEND offset=-1 失败后内容不变");

        CHECK_RET(fcntl(gfd, F_ADD_SEALS, F_SEAL_WRITE), 0,
                  "memfd 追加 F_SEAL_WRITE");
        CHECK_ERR(do_pwrite64(gfd, "B", 1, 2), EPERM,
                  "F_SEAL_GROW|F_SEAL_WRITE memfd pwrite64 返回 EPERM");
        CHECK_RET(do_pwrite64(gfd, "B", 0, 0), 0,
                  "F_SEAL_GROW|F_SEAL_WRITE memfd 零字节 pwrite64 返回 0");
        close(gfd);
    }
}

static void test_two_descriptions_append(void)
{
    char tmpl[] = "/tmp/test-two-desc-XXXXXX";
    int seed = mkstemp(tmpl);
    CHECK(seed >= 0, "mkstemp 创建双描述测试文件");
    if (seed < 0)
        return;
    CHECK_RET(do_pwrite64(seed, "AAAA", 4, 0), 4, "双描述测试写入基数据");
    close(seed);

    /* 同一路径的两个独立 open file description，O_APPEND 只属于其一。 */
    int plain = open(tmpl, O_RDWR);
    int app = open(tmpl, O_RDWR | O_APPEND);
    CHECK(plain >= 0 && app >= 0, "以 O_RDWR 与 O_RDWR|O_APPEND 分别打开同一文件");
    if (plain < 0 || app < 0) {
        if (plain >= 0)
            close(plain);
        if (app >= 0)
            close(app);
        unlink(tmpl);
        return;
    }

    /* O_APPEND 描述：pwrite64/pwritev2 追加且不动自身 SEEK_CUR。 */
    CHECK_RET(lseek(app, 0, SEEK_SET), 0, "双描述测试 app 描述 lseek 到 0");
    CHECK_RET(do_pwrite64(app, "BB", 2, 0), 2, "O_APPEND 描述 pwrite64 追加");
    CHECK(file_size_of(app) == 6, "O_APPEND 描述 pwrite64 后大小为 6");
    CHECK_RET(lseek(app, 0, SEEK_CUR), 0, "O_APPEND 描述 pwrite64 后 SEEK_CUR 为 0");
    struct iovec iov = iov_str("CC");
    CHECK_RET(do_pwritev2(app, &iov, 1, 0, 0), 2, "O_APPEND 描述 pwritev2 追加");
    CHECK_RET(lseek(app, 0, SEEK_CUR), 0, "O_APPEND 描述 pwritev2 后 SEEK_CUR 为 0");
    check_content(app, "AAAABBCC", "O_APPEND 描述追加后内容");

    /* 无 O_APPEND 描述：按偏移覆写，文件大小不变。 */
    CHECK_RET(lseek(plain, 0, SEEK_SET), 0, "双描述测试 plain 描述 lseek 到 0");
    CHECK_RET(do_pwrite64(plain, "XY", 2, 0), 2, "无 O_APPEND 描述 pwrite64 写回偏移 0");
    CHECK(file_size_of(plain) == 8, "无 O_APPEND 描述 pwrite64 后大小不变");
    CHECK_RET(lseek(plain, 0, SEEK_CUR), 0, "无 O_APPEND 描述 pwrite64 后 SEEK_CUR 为 0");
    iov = iov_str("ZW");
    CHECK_RET(do_pwritev2(plain, &iov, 1, 0, 0), 2, "无 O_APPEND 描述 pwritev2 写回偏移 0");
    check_content(plain, "ZWAABBCC", "无 O_APPEND 描述覆写后内容");
    CHECK(file_size_of(plain) == 8, "无 O_APPEND 描述 pwritev2 后大小不变");

    /* 交叉验证 RWF_APPEND/RWF_NOAPPEND：定位写都不移动 SEEK_CUR。 */
    iov = iov_str("DD");
    CHECK_RET(do_pwritev2(plain, &iov, 1, 0, RWF_APPEND), 2,
              "无 O_APPEND 描述 RWF_APPEND pwritev2 追加");
    CHECK_RET(lseek(plain, 0, SEEK_CUR), 0, "无 O_APPEND 描述 RWF_APPEND 后 SEEK_CUR 为 0");
    check_content(plain, "ZWAABBCCDD", "无 O_APPEND 描述 RWF_APPEND 后内容");
    iov = iov_str("EE");
    CHECK_RET(do_pwritev2(app, &iov, 1, 0, RWF_NOAPPEND), 2,
              "O_APPEND 描述 RWF_NOAPPEND pwritev2 写回偏移 0");
    CHECK_RET(lseek(app, 0, SEEK_CUR), 0, "O_APPEND 描述 RWF_NOAPPEND 后 SEEK_CUR 为 0");
    check_content(app, "EEAABBCCDD", "两个描述交叉写入后的最终内容");
    CHECK(file_size_of(app) == 10, "两个描述交叉写入后大小为 10");

    close(plain);
    close(app);
    unlink(tmpl);
}

static void test_zero_len_and_offset_overflow(void)
{
    char tmpl[] = "/tmp/test-zero-ovf-XXXXXX";
    int fd = mkstemp(tmpl);
    CHECK(fd >= 0, "mkstemp 创建零字节/溢出测试文件");
    if (fd < 0)
        return;
    CHECK_RET(do_pwrite64(fd, "AAAA", 4, 0), 4, "零字节/溢出测试写入基数据");

    /* 缺口①：0 字节向量在 RWF 标志校验前直接返回 0。 */
    struct iovec empty = iov_of("Z", 0);
    CHECK_RET(do_pwritev2(fd, &empty, 1, 0, 0x80000000U), 0,
              "pwritev2 空 iov offset=0 未知标志返回 0");
    CHECK_RET(do_pwritev2(fd, &empty, 1, 0, RWF_NOWAIT), 0,
              "pwritev2 空 iov offset=0 RWF_NOWAIT 返回 0");
    CHECK_RET(do_pwritev2(fd, &empty, 1, 0, RWF_APPEND | RWF_NOAPPEND), 0,
              "pwritev2 空 iov offset=0 APPEND|NOAPPEND 返回 0");
    CHECK_RET(do_pwritev2(fd, &empty, 1, -1, 0x80000000U), 0,
              "pwritev2 空 iov offset=-1 未知标志返回 0");
    CHECK_RET(do_pwritev2(fd, &empty, 1, -1, RWF_APPEND | RWF_NOAPPEND), 0,
              "pwritev2 空 iov offset=-1 APPEND|NOAPPEND 返回 0");
    CHECK_RET(do_pwritev2(fd, NULL, 0, 0, 0x80000000U), 0,
              "pwritev2 iovcnt=0 未知标志返回 0");
    CHECK_RET(do_pwritev2(fd, NULL, 0, -1, RWF_NOWAIT), 0,
              "pwritev2 iovcnt=0 offset=-1 RWF_NOWAIT 返回 0");

    char rbuf[8];
    struct iovec rd = iov_of(rbuf, 0);
    CHECK_RET(do_preadv2(fd, &rd, 1, 0, 0x80000000U), 0,
              "preadv2 空 iov offset=0 未知标志返回 0");
    CHECK_RET(do_preadv2(fd, &rd, 1, 0, RWF_APPEND | RWF_NOAPPEND), 0,
              "preadv2 空 iov offset=0 APPEND|NOAPPEND 返回 0");
    CHECK_RET(do_preadv2(fd, NULL, 0, -1, RWF_NOWAIT), 0,
              "preadv2 iovcnt=0 offset=-1 RWF_NOWAIT 返回 0");
    CHECK_RET(do_preadv2(fd, NULL, 0, 0, RWF_APPEND), 0,
              "preadv2 iovcnt=0 offset=0 RWF_APPEND 返回 0");

    /* 0 字节时描述符模式与定位能力仍先返回 EBADF/ESPIPE。 */
    int ro = open(tmpl, O_RDONLY);
    CHECK(ro >= 0, "零字节测试打开只读 fd");
    if (ro >= 0) {
        CHECK_ERR(do_pwritev2(ro, &empty, 1, 0, 0x80000000U), EBADF,
                  "只读 fd 0 字节 pwritev2 offset=0 返回 EBADF");
        CHECK_ERR(do_pwritev2(ro, &empty, 1, -1, 0x80000000U), EBADF,
                  "只读 fd 0 字节 pwritev2 offset=-1 返回 EBADF");
        close(ro);
    }
    int wo = open(tmpl, O_WRONLY);
    CHECK(wo >= 0, "零字节测试打开只写 fd");
    if (wo >= 0) {
        CHECK_ERR(do_preadv2(wo, &rd, 1, 0, 0), EBADF,
                  "只写 fd 0 字节 preadv2 返回 EBADF");
        CHECK_ERR(do_preadv2(wo, &rd, 1, -1, 0x80000000U), EBADF,
                  "只写 fd 0 字节 preadv2 offset=-1 返回 EBADF");
        close(wo);
    }
    int p[2];
    CHECK_RET(pipe(p), 0, "零字节测试创建管道");
    CHECK_ERR(do_preadv2(p[1], &rd, 1, -1, 0x80000000U), EBADF,
              "管道写端 0 字节 preadv2 返回 EBADF");
    CHECK_ERR(do_preadv2(p[0], &rd, 1, 0, 0), ESPIPE,
              "管道 0 字节 preadv2 offset=0 返回 ESPIPE");
    CHECK_ERR(do_pwritev2(p[1], &empty, 1, 0, 0), ESPIPE,
              "管道 0 字节 pwritev2 offset=0 返回 ESPIPE");
    close(p[0]);
    close(p[1]);

    /* 缺口②：offset + len > INT64_MAX 先于标志/密封/追加返 EINVAL。 */
    char obuf[2] = {'B', 'B'};
    struct iovec oiov = iov_of(obuf, sizeof(obuf));
    int fl = fcntl(fd, F_GETFL);
    CHECK_RET(fcntl(fd, F_SETFL, fl | O_APPEND), 0, "溢出测试置 O_APPEND");
    CHECK_ERR(do_pwrite64(fd, "B", 1, INT64_MAX), EINVAL,
              "O_APPEND pwrite64 INT64_MAX,len=1 返回 EINVAL");
    CHECK(file_size_of(fd) == 4, "溢出 EINVAL 后文件大小不变");
    CHECK_ERR(do_pwrite64(fd, "BB", 2, INT64_MAX - 1), EINVAL,
              "pwrite64 INT64_MAX-1,len=2 返回 EINVAL");
    CHECK_ERR(do_pwritev2(fd, &oiov, 1, INT64_MAX, RWF_APPEND), EINVAL,
              "RWF_APPEND pwritev2 INT64_MAX,len=2 返回 EINVAL");
    CHECK_ERR(do_pwritev2(fd, &oiov, 1, INT64_MAX, 0x80000000U), EINVAL,
              "pwritev2 INT64_MAX,len=2 未知标志返回 EINVAL");
    CHECK_ERR(do_pwritev2(fd, &oiov, 1, INT64_MAX - 1, 0), EINVAL,
              "O_APPEND pwritev2 INT64_MAX-1,len=2 返回 EINVAL");
    CHECK(file_size_of(fd) == 4, "pwritev2 溢出后文件大小不变");

    struct iovec riov = iov_of(rbuf, 2);
    CHECK_ERR(do_preadv2(fd, &riov, 1, INT64_MAX, 0x80000000U), EINVAL,
              "preadv2 INT64_MAX,len=2 未知标志返回 EINVAL");
    CHECK_ERR(do_pread64(fd, rbuf, 2, INT64_MAX), EINVAL,
              "pread64 INT64_MAX,len=2 返回 EINVAL");
    CHECK_RET(do_pread64(fd, rbuf, 0, INT64_MAX), 0,
              "pread64 INT64_MAX,len=0 返回 0");
    CHECK_RET(do_pwrite64(fd, "B", 0, INT64_MAX), 0,
              "pwrite64 INT64_MAX,len=0 返回 0");

    /* 未溢出时 O_APPEND/RWF_APPEND 正常追加到 EOF。 */
    CHECK_RET(do_pwrite64(fd, "BB", 2, INT64_MAX - 2), 2,
              "O_APPEND pwrite64 INT64_MAX-2,len=2 追加成功");
    check_content(fd, "AAAABB", "O_APPEND 未溢出追加后内容");
    CHECK_RET(fcntl(fd, F_SETFL, fl), 0, "溢出测试清除 O_APPEND");
    oiov = iov_str("CC");
    CHECK_RET(do_pwritev2(fd, &oiov, 1, INT64_MAX - 2, RWF_APPEND), 2,
              "RWF_APPEND pwritev2 INT64_MAX-2,len=2 追加成功");
    check_content(fd, "AAAABBCC", "RWF_APPEND 未溢出追加后内容");

    /* F_SEAL_WRITE memfd 溢出时 EINVAL 优先于 EPERM。 */
    int mfd = make_memfd("pwovf");
    CHECK(mfd >= 0, "memfd_create 创建溢出测试 memfd");
    if (mfd >= 0) {
        CHECK_RET(write(mfd, "AAAA", 4), 4, "溢出测试 memfd 写入数据");
        CHECK_RET(fcntl(mfd, F_ADD_SEALS, F_SEAL_WRITE), 0,
                  "溢出测试 memfd 添加 F_SEAL_WRITE");
        CHECK_ERR(do_pwrite64(mfd, "BB", 2, INT64_MAX), EINVAL,
                  "F_SEAL_WRITE memfd pwrite64 INT64_MAX,len=2 返回 EINVAL");
        oiov = iov_str("BB");
        CHECK_ERR(do_pwritev2(mfd, &oiov, 1, INT64_MAX, 0), EINVAL,
                  "F_SEAL_WRITE memfd pwritev2 INT64_MAX,len=2 返回 EINVAL");
        CHECK_ERR(do_pwritev2(mfd, &oiov, 1, INT64_MAX - 1, 0), EINVAL,
                  "F_SEAL_WRITE memfd pwritev2 INT64_MAX-1,len=2 返回 EINVAL");
        close(mfd);
    }

    close(fd);
    unlink(tmpl);
}

int main(void)
{
    TEST_START("pwrite64/pwritev2/preadv2 O_APPEND 与 RWF 标志 Linux ABI");

    test_pwrite64_append_fcntl();
    test_pwrite64_append_at_open();
    test_pwritev2_positioned_append();
    test_pwritev2_stream_offset();
    test_preadv2_flags();
    test_error_ordering_pwritev2();
    test_error_ordering_preadv2();
    test_error_ordering_pwrite64();
    test_memfd_append();
    test_memfd_seals();
    test_two_descriptions_append();
    test_zero_len_and_offset_overflow();

    TEST_DONE();
}
