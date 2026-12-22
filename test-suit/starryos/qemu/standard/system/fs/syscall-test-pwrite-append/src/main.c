#define _GNU_SOURCE

#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/utsname.h>
#include <time.h>
#include <unistd.h>

#define COUNT(a) (sizeof(a) / sizeof((a)[0]))
#define UNKNOWN 0x80000000U

#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
/* Older libc headers may lack the newer Linux RWF bits. */
#ifndef RWF_NOAPPEND
#define RWF_NOAPPEND 0x20
#endif
#ifndef F_SEAL_FUTURE_WRITE
#define F_SEAL_FUTURE_WRITE 0x0010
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

static off_t file_size_of(int fd)
{
    struct stat st;
    return fstat(fd, &st) == 0 ? st.st_size : -1;
}

static void check_content(int fd, const char *expect, const char *msg)
{
    char got[64] = {0};
    ssize_t n = do_pread64(fd, got, sizeof(got) - 1, 0);
    CHECK(n == (ssize_t)strlen(expect) && strcmp(got, expect) == 0, msg);
}

static int require_fd(int fd)
{
    if (fd < 0) {
        perror("descriptor setup");
        exit(EXIT_FAILURE);
    }
    return fd;
}

static int make_memfd(const char *name)
{
    return require_fd(syscall(SYS_memfd_create, name, MFD_ALLOW_SEALING));
}

static int reopen_fd(int fd, int flags)
{
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
    return open(path, flags);
}

static void make_pipe(int p[2])
{
    if (pipe(p) != 0)
        exit(EXIT_FAILURE);
}

static int temporary(int *peer, int flags)
{
    char path[PATH_MAX] = "/tmp/pwrite-XXXXXX";
    if (getenv("STARRY_TEST_TMPDIR") &&
        test_workspace_path(path, sizeof(path), "pwrite-XXXXXX") < 0)
        exit(EXIT_FAILURE);
    int fd = require_fd(mkstemp(path));
    if (peer)
        *peer = open(path, flags);
    CHECK_CLEANUP(unlink(path) == 0, "unlink temporary file");
    if (peer)
        require_fd(*peer);
    return fd;
}

static void seek_to(int fd, off_t off)
{
    CHECK_RET(lseek(fd, off, SEEK_SET), off, "set cursor");
}

static void cursor(int fd, off_t off)
{
    CHECK_RET(lseek(fd, 0, SEEK_CUR), off, "check cursor");
}

/* 1. Append, RWF Flags & Cursor */

struct write_step {
    int off, flags, pos;
    const char *data, *expected;
};

static void check_steps(int fd, const struct write_step *steps, size_t count)
{
    for (size_t i = 0; i < count; i++) {
        const struct write_step *s = &steps[i];
        struct iovec v = { (void *)s->data, strlen(s->data) };
        int flags = fcntl(fd, F_GETFL);
        CHECK_RET(do_pwritev2(fd, &v, 1, s->off, s->flags), v.iov_len, s->expected);
        cursor(fd, s->pos);
        check_content(fd, s->expected, "vector content");
        CHECK(flags >= 0 && flags == fcntl(fd, F_GETFL), "flags remain local to call");
    }
}

static void test_append(int fd)
{
    CHECK_RET(do_pwrite64(fd, "AAAA", 4, 0), 4, "seed");
    cursor(fd, 0);
    CHECK_RET(file_size_of(fd), 4, "initial size");
    CHECK_RET(fcntl(fd, F_SETFL, O_APPEND), 0, "enable append");
    CHECK_RET(do_pwrite64(fd, "BB", 2, 0), 2, "append at offset zero");
    check_content(fd, "AAAABB", "first append");
    CHECK_RET(do_pwrite64(fd, "CC", 2, 1), 2, "append at nonzero offset");
    CHECK_RET(do_pwrite64(fd, "", 0, 0), 0, "empty append");
    CHECK_RET(file_size_of(fd), 8, "append size");
    check_content(fd, "AAAABBCC", "two appends");
    cursor(fd, 0);

    const struct write_step steps[] = {
        { 0, 0, 0, "DD", "AAAABBCCDD" },
        { 0, RWF_NOAPPEND, 0, "EE", "EEAABBCCDD" },
        { 1, RWF_NOAPPEND, 0, "F", "EFAABBCCDD" },
        { -1, RWF_NOAPPEND, 2, "GG", "GGAABBCCDD" },
        { -1, 0, 12, "HH", "GGAABBCCDDHH" },
        { -1, RWF_NOAPPEND, 4, "II", "GGIIBBCCDDHH" },
        { -1, RWF_APPEND, 4, "", "GGIIBBCCDDHH" },
    };
    check_steps(fd, steps, 5);
    seek_to(fd, 2);
    check_steps(fd, steps + 5, COUNT(steps) - 5);
    CHECK_RET(fcntl(fd, F_SETFL, 0), 0, "clear append");
    CHECK_RET(do_pwrite64(fd, "XY", 2, 0), 2, "overwrite");
    check_content(fd, "XYIIBBCCDDHH", "append cleared");
    cursor(fd, 4);
    close(fd);
}

static void test_descriptions(void)
{
    int app, fd = temporary(&app, O_RDWR | O_APPEND);
    CHECK_RET(do_pwrite64(app, "AB", 2, 0), 2, "open append");
    CHECK_RET(do_pwrite64(app, "CD", 2, 0), 2, "open append again");
    check_content(app, "ABCD", "open append content");
    CHECK_RET(do_pwrite64(app, "BB", 2, 0), 2, "append on first description");
    CHECK_RET(file_size_of(app), 6, "append size");
    struct iovec v = { "CC", 2 };
    CHECK_RET(do_pwritev2(app, &v, 1, 0, 0), 2, "vector append");
    check_content(app, "ABCDBBCC", "appended twice");
    CHECK_RET(do_pwrite64(fd, "XY", 2, 0), 2, "plain overwrite");
    check_content(fd, "XYCDBBCC", "independent open");
    CHECK_RET(do_pwritev2(fd, &v, 1, 0, 0), 2, "plain vector overwrite");
    check_content(fd, "CCCDBBCC", "plain vector content");
    CHECK_RET(do_pwritev2(fd, &v, 1, 0, RWF_APPEND), 2, "force append");
    check_content(fd, "CCCDBBCCCC", "forced append content");
    v.iov_base = "EE";
    CHECK_RET(do_pwritev2(app, &v, 1, 0, RWF_NOAPPEND), 2, "force overwrite");
    check_content(app, "EECDBBCCCC", "forced overwrite content");
    CHECK_RET(file_size_of(app), 10, "shared size");
    cursor(fd, 0);
    cursor(app, 0);
    close(fd);
    close(app);
}

static void test_sync(int fd)
{
    const struct write_step steps[] = {
        { 0, RWF_DSYNC, 0, "ABCD", "ABCD" },
        { 4, RWF_SYNC, 0, "EF", "ABCDEF" },
        { 0, RWF_DSYNC | RWF_SYNC, 0, "GH", "GHCDEF" },
        { 0, RWF_SYNC, 0, "", "GHCDEF" },
        { -1, RWF_SYNC, 2, "IJ", "IJCDEF" },
        { -1, RWF_DSYNC, 4, "KL", "IJKLEF" },
        { -1, RWF_SYNC | RWF_DSYNC, 6, "MN", "IJKLMN" },
    };
    const struct write_step stream[] = {
        { -1, 0, 4, "QR", "IJQRMN" },
        { -1, RWF_APPEND, 8, "OP", "IJQRMNOP" },
    };
    check_steps(fd, steps, COUNT(steps));
    seek_to(fd, 2);
    check_steps(fd, stream, COUNT(stream));
    close(fd);
}

static void test_vectors(void)
{
    int fd = temporary(NULL, 0);
    char buf[8] = {0};
    struct iovec w = { "abcd", 4 }, r = { buf, sizeof(buf) };
    CHECK_RET(syscall(SYS_pwritev, fd, &w, 1, 0L, 0L), 4, "pwritev");
    CHECK_RET(syscall(SYS_preadv, fd, &r, 1, 0L, 0L), 4, "preadv");
    CHECK(strcmp(buf, "abcd") == 0, "direct vector round trip");
    CHECK_ERR(syscall(SYS_pwritev, fd, &w, 1, -1L, -1L), EINVAL, "negative pwritev");
    CHECK_ERR(syscall(SYS_preadv, fd, &r, 1, -1L, -1L), EINVAL, "negative preadv");
    CHECK_RET(fcntl(fd, F_SETFL, O_APPEND), 0, "set append");
    w.iov_base = "XXXX";
    CHECK_RET(syscall(SYS_pwritev, fd, &w, 1, 0L, 0L), 4, "direct append");
    CHECK_RET(file_size_of(fd), 8, "direct append size");
    check_content(fd, "abcdXXXX", "direct append content");
    const unsigned flags[] = { RWF_NOAPPEND, RWF_APPEND, RWF_HIPRI | RWF_DSYNC | RWF_SYNC };
    for (size_t i = 0; i < COUNT(flags); i++) {
        memset(buf, 0, sizeof(buf));
        CHECK_RET(do_preadv2(fd, &r, 1, 0, flags[i]), 8, "accepted read flags");
        CHECK(memcmp(buf, "abcdXXXX", 8) == 0, "read flags preserve content");
    }
    cursor(fd, 0);
    seek_to(fd, 1);
    CHECK_RET(do_preadv2(fd, &r, 1, -1, RWF_NOAPPEND), 7, "stream read");
    CHECK(memcmp(buf, "bcdXXXX", 7) == 0, "stream suffix");
    cursor(fd, 8);
    close(fd);
    fd = require_fd(open("/dev/null", O_WRONLY));
    CHECK_RET(do_pwritev2(fd, &w, 1, 0, RWF_SYNC), 4, "sync to null");
    close(fd);
}

/* 2. Error Ordering & Special Descriptors */

static void test_order(int fd, int writing, int end, int wrong)
{
    long (*vector)(int, const struct iovec *, int, off_t, unsigned) =
        writing ? do_pwritev2 : do_preadv2;
    int scalar = writing ? SYS_pwrite64 : SYS_pread64;
    int stream = writing ? SYS_writev : SYS_readv;
    char buf[2] = { 'a', 'b' };
    void *bad = (void *)UINTPTR_MAX;
    struct iovec v = { buf, 2 }, empty = { buf, 0 }, fault = { bad, 2 };
    int invalid[] = { -1, require_fd(reopen_fd(fd, writing ? O_RDONLY : O_WRONLY)),
                      require_fd(reopen_fd(fd, O_PATH)), require_fd(open("/tmp", O_PATH | O_DIRECTORY)) };
    for (size_t i = 0; i < COUNT(invalid); i++) {
        int x = invalid[i];
        CHECK_ERR(syscall(scalar, x, buf, 2, -1L), EINVAL, "negative before fd");
        CHECK_ERR(vector(x, &v, 1, -2, 0), EINVAL, "negative vector before fd");
        CHECK_ERR(syscall(scalar, x, bad, 2, 0L), EBADF, "fd before address");
        CHECK_ERR(syscall(scalar, x, buf, 2, 0L), EBADF, "scalar mode");
        CHECK_ERR(syscall(scalar, x, buf, 0, 0L), EBADF, "empty scalar mode");
        CHECK_ERR(syscall(stream, x, bad, 1), EBADF, "mode before iovec");
        for (int off = -1; off <= 0; off++) {
            CHECK_ERR(vector(x, &v, 1, off, 0), EBADF, "vector mode");
            CHECK_ERR(vector(x, &v, 1, off, UNKNOWN), EBADF, "mode before flags");
            CHECK_ERR(vector(x, bad, 1, off, 0), EBADF, "mode before address");
            CHECK_ERR(vector(x, &empty, 1, off, UNKNOWN), EBADF, "mode before empty");
            CHECK_ERR(vector(x, &empty, 1, off, 0), EBADF, "empty vector mode");
        }
        if (x >= 0)
            close(x);
    }
    CHECK_ERR(syscall(scalar, end, buf, 2, -1L), EINVAL, "negative before pipe");
    CHECK_ERR(syscall(scalar, end, bad, 2, 0L), ESPIPE, "pipe before address");
    CHECK_ERR(syscall(scalar, end, buf, 2, 0L), ESPIPE, "positioned pipe");
    CHECK_ERR(syscall(scalar, wrong, buf, 2, 0L), ESPIPE, "pipe before direction");
    CHECK_ERR(vector(end, bad, 1, 0, 0), ESPIPE, "pipe before iovec");
    CHECK_ERR(vector(end, &v, 1, 0, UNKNOWN), ESPIPE, "pipe before flags");
    CHECK_ERR(vector(end, &v, 1, 0, 0), ESPIPE, "positioned pipe vector");
    CHECK_ERR(vector(end, &empty, 1, 0, 0), ESPIPE, "empty pipe vector");
    CHECK_ERR(vector(wrong, &v, 1, 0, 0), ESPIPE, "positioned wrong end");
    CHECK_ERR(vector(wrong, &empty, 1, 0, 0), ESPIPE, "empty wrong end");
    CHECK_ERR(vector(wrong, &v, 1, -1, 0), EBADF, "stream wrong end");
    CHECK_ERR(vector(wrong, &empty, 1, -1, UNKNOWN), EBADF, "direction before flags");
    CHECK_ERR(vector(wrong, &empty, 1, -1, 0), EBADF, "empty stream wrong end");

    CHECK_ERR(syscall(scalar, fd, buf, 2, -1L), EINVAL, "negative scalar");
    CHECK_ERR(vector(fd, &v, 1, -2, 0), EINVAL, "negative vector");
    CHECK_ERR(vector(fd, &v, 1, -2, UNKNOWN), EINVAL, "negative before flags");
    CHECK_ERR(vector(fd, &v, 2000, 0, 0), EINVAL, "excess iovcnt");
    CHECK_ERR(vector(fd, &v, 2000, 0, UNKNOWN), EINVAL, "count before flags");
    CHECK_ERR(syscall(scalar, fd, bad, 0, 0L), EFAULT, "empty above ceiling");
    CHECK_RET(syscall(scalar, fd, (void *)0x1000, 0, 0L), 0, "empty low address");
    CHECK_ERR(syscall(stream, fd, bad, 1), EFAULT, "invalid vector array");
    CHECK_ERR(syscall(stream, fd, &fault, 1), EFAULT, "invalid segment");
    CHECK_ERR(syscall(scalar, fd, bad, 2, INT64_MAX), EFAULT, "address before overflow");
    CHECK_ERR(vector(fd, &fault, 1, INT64_MAX, 0), EFAULT, "segment before overflow");
    CHECK_ERR(vector(fd, bad, 1, INT64_MAX, 0), EFAULT, "array before overflow");
    CHECK_RET(syscall(scalar, fd, buf, 0, INT64_MAX), 0, "empty at maximum");
    CHECK_ERR(vector(fd, &v, 1, INT64_MAX, UNKNOWN), EINVAL, "overflow before flags");
    for (off_t delta = 0; delta <= 1; delta++) {
        CHECK_ERR(syscall(scalar, fd, buf, 2, INT64_MAX - delta), EINVAL, "scalar overflow");
        CHECK_ERR(vector(fd, &v, 1, INT64_MAX - delta, 0), EINVAL, "vector overflow");
    }
    unsigned flags[] = { UNKNOWN, RWF_NOWAIT, RWF_APPEND | RWF_NOAPPEND };
    for (size_t i = 0; i < COUNT(flags); i++) {
        int error = flags[i] == (RWF_APPEND | RWF_NOAPPEND) ? EINVAL : EOPNOTSUPP;
        CHECK_ERR(vector(fd, &v, 1, 0, flags[i]), error, "invalid flags");
        for (int off = -1; off <= 0; off++) {
            CHECK_RET(vector(fd, &empty, 1, off, flags[i]), 0, "empty ignores flags");
            CHECK_RET(vector(fd, NULL, 0, off, flags[i]), 0, "no vectors ignores flags");
        }
    }
    CHECK_RET(vector(fd, NULL, 0, 0, RWF_APPEND), 0, "empty append");
}

static void test_errors(void)
{
    int fd = temporary(NULL, 0), p[2];
    make_pipe(p);
    CHECK_RET(do_pwrite64(fd, "AAAA", 4, 0), 4, "seed");
    CHECK_RET(fcntl(fd, F_SETFL, O_APPEND), 0, "append before overflow");
    test_order(fd, 1, p[1], p[0]);
    test_order(fd, 0, p[0], p[1]);
    char buf[2];
    struct iovec v = { "CC", 2 }, r = { buf, 2 };
    CHECK_ERR(do_pwritev2(fd, &v, 1, INT64_MAX, RWF_APPEND), EINVAL, "overflow before append");
    check_content(fd, "AAAA", "errors preserve data");
    CHECK_RET(do_pwrite64(fd, "BB", 2, INT64_MAX - 2), 2, "last valid range");
    check_content(fd, "AAAABB", "append at valid boundary");
    CHECK_RET(fcntl(fd, F_SETFL, 0), 0, "clear append");
    CHECK_RET(do_pwritev2(fd, &v, 1, INT64_MAX - 2, RWF_APPEND), 2, "last valid vector");
    check_content(fd, "AAAABBCC", "vector at valid boundary");
    cursor(fd, 0);
    close(fd);
    CHECK_RET(do_pwritev2(p[1], &v, 1, -1, 0), 2, "stream pipe write");
    CHECK_RET(do_pwritev2(p[1], &v, 1, -1, RWF_DSYNC), 2, "sync pipe write");
    close(p[1]);
    CHECK_RET(do_preadv2(p[0], &r, 1, -1, 0), 2, "stream pipe read");
    CHECK(read(p[0], buf, 2) == 2 && !memcmp(buf, "CC", 2), "sync pipe data");
    close(p[0]);
}

static void test_directory(void)
{
    int fd = require_fd(open("/tmp", O_RDONLY | O_DIRECTORY));
    char buf[2];
    struct iovec v = { buf, 2 }, empty = { buf, 0 };
    CHECK_ERR(read(fd, buf, 2), EISDIR, "directory read");
    CHECK_ERR(readv(fd, &v, 1), EISDIR, "directory readv");
    CHECK_ERR(do_pread64(fd, buf, 2, INT64_MAX), EINVAL, "overflow before directory");
    CHECK_ERR(do_pread64(fd, (void *)16, 2, 0), EISDIR, "directory before copy");
    for (int i = 0; i <= 1; i++) {
        CHECK_ERR(do_pread64(fd, buf, 2 * i, 0), EISDIR, "directory scalar");
        CHECK_ERR(do_pread64(fd, (void *)-1, i, 0), EFAULT, "ceiling before directory");
        CHECK_ERR(do_preadv2(fd, &v, 1, -i, 0), EISDIR, "directory vector");
        CHECK_RET(do_preadv2(fd, &empty, 1, -i, 0), 0, "empty directory vector");
    }
    close(fd);
}

static void test_special(void)
{
    uint64_t mask = 0;
    struct { int fd; const char *name; int readable, write_error; } cases[] = {
        { epoll_create1(0), "epoll", 0, EINVAL },
        { syscall(SYS_pidfd_open, getpid(), 0), "pidfd", 0, EINVAL },
        { syscall(SYS_eventfd2, 0, O_NONBLOCK), "eventfd", 1, 0 },
        { syscall(SYS_timerfd_create, CLOCK_MONOTONIC, O_NONBLOCK), "timerfd", 1, EINVAL },
        { syscall(SYS_signalfd4, -1, &mask, sizeof(mask), O_NONBLOCK), "signalfd", 1, EINVAL },
        { syscall(SYS_inotify_init1, O_NONBLOCK), "inotify", 1, EBADF },
    };
    struct iovec empty = { &mask, 0 }, bad = { (void *)-1, 2 }, v = { "AB", 2 };
    for (size_t i = 0; i < COUNT(cases); i++) {
        int fd = require_fd(cases[i].fd);
        const char *name = cases[i].name;
        if (cases[i].readable) {
            CHECK_RET(readv(fd, &empty, 1), 0, name);
            CHECK_RET(do_preadv2(fd, &empty, 1, -1, 0), 0, name);
        } else {
            CHECK_ERR(read(fd, &mask, 0), EINVAL, name);
            CHECK_ERR(readv(fd, &v, 0), EINVAL, name);
            CHECK_ERR(readv(fd, &empty, 1), EINVAL, name);
            CHECK_ERR(syscall(SYS_readv, fd, (void *)-1, 1), EINVAL, name);
            CHECK_ERR(readv(fd, &bad, 1), EINVAL, name);
            CHECK_ERR(do_preadv2(fd, &v, 0, -1, 0), EINVAL, name);
            CHECK_ERR(do_preadv2(fd, &empty, 1, -1, 0), EINVAL, name);
            CHECK_ERR(do_preadv2(fd, (void *)-1, 1, -1, 0), EINVAL, name);
            CHECK_ERR(writev(fd, &v, 1), EINVAL, name);
        }
        if (cases[i].write_error)
            CHECK_ERR(writev(fd, &empty, 1), cases[i].write_error, name);
        else
            CHECK_RET(writev(fd, &empty, 1), 0, name);
        close(fd);
    }
}

static void test_cursor_overflow(void)
{
    int fd = temporary(NULL, 0);
    char buf[2] = { 'a', 'b' };
    struct iovec one = { buf, 1 }, empty = { buf, 0 };
    CHECK_RET(lseek(fd, INT64_MAX, SEEK_SET), INT64_MAX, "定位到最大有符号偏移");
    CHECK_ERR(read(fd, buf, 1), EINVAL, "隐式 read 范围溢出");
    CHECK_ERR(write(fd, buf, 1), EINVAL, "隐式 write 范围溢出");
    CHECK_ERR(do_preadv2(fd, &one, 1, -1, 0), EINVAL, "隐式 preadv2 范围溢出");
    CHECK_RET(fcntl(fd, F_SETFL, O_APPEND), 0, "设置追加写");
    CHECK_ERR(write(fd, buf, 1), EINVAL, "溢出先于 O_APPEND 重定位");
    const unsigned flags[] = { 0, RWF_APPEND, UNKNOWN };
    for (size_t i = 0; i < COUNT(flags); i++) {
        CHECK_ERR(do_pwritev2(fd, &one, 1, -1, flags[i]), EINVAL, "隐式溢出先于写标志");
        CHECK_RET(do_pwritev2(fd, &empty, 1, -1, flags[i]), 0, "空向量不溢出");
    }
    CHECK_RET(read(fd, buf, 0), 0, "最大偏移零长度读");
    CHECK_RET(write(fd, buf, 0), 0, "最大偏移零长度写");
    CHECK_RET(do_preadv2(fd, &empty, 1, -1, 0), 0, "最大偏移空向量读");
    CHECK_RET(lseek(fd, 0, SEEK_CUR), INT64_MAX, "失败与零长度操作不移动游标");
    CHECK_RET(lseek(fd, INT64_MAX - 1, SEEK_SET), INT64_MAX - 1, "最大偏移前一字节");
    CHECK_ERR(read(fd, buf, 2), EINVAL, "两字节读跨越最大偏移");
    CHECK_ERR(write(fd, buf, 2), EINVAL, "两字节写跨越最大偏移");
    CHECK_RET(file_size_of(fd), 0, "普通文件溢出拒绝追加");
    close(fd);
    fd = make_memfd("cursor");
    CHECK_RET(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE), 0, "密封游标测试文件");
    CHECK_RET(lseek(fd, INT64_MAX, SEEK_SET), INT64_MAX, "密封后重新定位");
    CHECK_ERR(write(fd, buf, 1), EINVAL, "write 溢出先于密封");
    CHECK_ERR(do_pwritev2(fd, &one, 1, -1, 0), EINVAL, "pwritev2 溢出先于密封");
    CHECK_RET(write(fd, buf, 0), 0, "密封后零长度写");
    CHECK_RET(do_pwritev2(fd, &empty, 1, -1, 0), 0, "密封后空向量写");
    CHECK_RET(lseek(fd, 0, SEEK_SET), 0, "密封后回到起点");
    CHECK_ERR(do_pwrite64(fd, buf, 2, INT64_MAX), EINVAL, "overflow before seal");
    CHECK_ERR(do_pwritev2(fd, &one, 1, INT64_MAX, 0), EINVAL, "overflow before seal");
    CHECK_ERR(do_pwrite64(fd, (void *)-1, 2, 0), EFAULT, "address before seal");
    one.iov_base = (void *)-1;
    CHECK_ERR(do_pwritev2(fd, &one, 1, 0, 0), EFAULT, "segment before seal");
    one.iov_base = (void *)1;
    CHECK_ERR(do_pwritev2(fd, &one, 1, -1, 0), EPERM, "密封先于向量数据复制");
    CHECK_ERR(syscall(SYS_write, fd, (void *)-1, 4), EFAULT, "write 地址越界先于密封");
    CHECK_RET(file_size_of(fd), 0, "范围错误不修改文件大小");
    close(fd);
}


/* 3. Memfd Seals & Transfers */

static int apply_seal(int fd, int seal, int reopen)
{
    CHECK_RET(fcntl(fd, F_ADD_SEALS, seal), 0, "add seals");
    if (reopen) {
        int other = require_fd(reopen_fd(fd, O_RDWR));
        close(fd);
        fd = other;
    }
    CHECK_RET(fcntl(fd, F_GET_SEALS), seal, "seals persist");
    return fd;
}

static int sealed(int seal, int reopen)
{
    int fd = make_memfd("sealed");
    CHECK_RET(write(fd, "AAAA", 4), 4, "seed memfd");
    return apply_seal(fd, seal, reopen);
}

enum operation { WRITE, WRITEV, PWRITE, POSITIONED, STREAM, SYNC_STREAM };

static long write_op(int fd, enum operation op, void *data, size_t len, off_t pos)
{
    struct iovec v = { data, len };
    switch (op) {
    case WRITE: return write(fd, data, len);
    case WRITEV: return writev(fd, &v, 1);
    case PWRITE: return do_pwrite64(fd, data, len, pos);
    case POSITIONED: return do_pwritev2(fd, &v, 1, pos, 0);
    case STREAM: return do_pwritev2(fd, &v, 1, -1, 0);
    case SYNC_STREAM: return do_pwritev2(fd, &v, 1, -1, RWF_SYNC);
    }
    abort();
}

static void test_writes(int seal, int reopen, int pos, int allowed)
{
    const char *names[] = { "write", "writev", "pwrite64", "pwritev2", "stream", "sync" };
    for (int op = WRITE; op <= SYNC_STREAM; op++) {
        int fd = sealed(seal, reopen);
        char label[96];
        snprintf(label, sizeof(label), "%s seal=%d reopen=%d pos=%d", names[op], seal, reopen, pos);
        seek_to(fd, pos);
        if (seal == F_SEAL_WRITE && op == POSITIONED) {
            struct iovec v = { "bb", 2 };
            CHECK_ERR(do_pwritev2(fd, &v, 1, 0, RWF_NOAPPEND), EPERM, "sealed override");
        }
        CHECK_RET(write_op(fd, op, "bb", 0, pos), 0, label);
        cursor(fd, pos);
        check_content(fd, "AAAA", label);
        if (allowed)
            CHECK_RET(write_op(fd, op, "bb", 2, pos), 2, label);
        else
            CHECK_ERR(write_op(fd, op, "bb", 2, pos), EPERM, label);
        cursor(fd, pos + (allowed && op != PWRITE && op != POSITIONED ? 2 : 0));
        CHECK_RET(file_size_of(fd), 4, label);
        check_content(fd, allowed ? "AAbb" : "AAAA", label);
        close(fd);
    }
}

static void test_pages(int reopen)
{
    /* End the first page at a 2 MiB boundary even on large-folio hosts. */
    const off_t end = 1 << 21, start = end - 4096;
    char data[4101], got[4100];
    memset(data, 'b', sizeof(data));
    for (int op = WRITE; op <= SYNC_STREAM; op++) {
        int fd = make_memfd("pages");
        CHECK_RET(ftruncate(fd, end + 4), 0, "partial final page");
        CHECK_RET(do_pwrite64(fd, "tail", 4, end), 4, "seed tail");
        fd = apply_seal(fd, F_SEAL_GROW, reopen);
        seek_to(fd, start);
        CHECK_RET(write_op(fd, op, data, sizeof(data), start), 4096, "commit full page only");
        cursor(fd, op == PWRITE || op == POSITIONED ? start : end);
        seek_to(fd, end);
        CHECK_ERR(write_op(fd, op, data, 5, end), EPERM, "reject partial page growth");
        cursor(fd, end);
        CHECK_RET(file_size_of(fd), end + 4, "preserve size");
        CHECK(do_pread64(fd, got, sizeof(got), start) == 4100 &&
              !memcmp(got, data, 4096) && !memcmp(got + 4096, "tail", 4), "exact short write");
        close(fd);
    }
}

static void test_sealed_append(int reopen)
{
    int fd = sealed(F_SEAL_GROW, reopen);
    struct iovec v = { "bb", 2 }, empty = { "", 0 };
    seek_to(fd, 0);
    CHECK_RET(do_pwritev2(fd, &v, 1, -1, RWF_SYNC), 2, "sync overwrite");
    cursor(fd, 2);
    seek_to(fd, 3);
    CHECK_ERR(do_pwritev2(fd, &v, 1, -1, RWF_SYNC), EPERM, "sync crosses EOF");
    cursor(fd, 3);
    check_content(fd, "bbAA", "failed sync preserves content");
    seek_to(fd, 0);
    CHECK_RET(fcntl(fd, F_SETFL, O_APPEND), 0, "append sealed");
    CHECK_ERR(do_pwrite64(fd, "x", 1, 0), EPERM, "append grows");
    CHECK_RET(do_pwrite64(fd, "", 0, 0), 0, "empty append");
    for (int off = 0; off >= -1; off--) {
        CHECK_ERR(do_pwritev2(fd, &v, 1, off, 0), EPERM, "append denied");
        CHECK_RET(do_pwritev2(fd, &v, 1, off, RWF_NOAPPEND), 2, "overwrite allowed");
        cursor(fd, -2 * off);
    }
    CHECK_RET(do_pwritev2(fd, &empty, 1, -1, RWF_APPEND), 0, "empty append");
    cursor(fd, 2);
    CHECK_RET(fcntl(fd, F_SETFL, 0), 0, "clear append");
    CHECK_ERR(do_pwritev2(fd, &v, 1, -1, RWF_APPEND), EPERM, "forced append denied");
    cursor(fd, 2);
    CHECK_RET(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE), 0, "combine seals");
    CHECK_ERR(do_pwrite64(fd, "x", 1, 0), EPERM, "overwrite denied");
    CHECK_ERR(do_pwritev2(fd, &v, 1, 0, RWF_NOAPPEND), EPERM, "override denied");
    CHECK_RET(do_pwrite64(fd, "", 0, 0), 0, "empty sealed write");
    CHECK_RET(do_pwritev2(fd, &empty, 1, -1, RWF_APPEND), 0, "empty sealed append");
    check_content(fd, "bbAA", "combined seals");
    close(fd);
}

static void test_resize(int seal, int reopen)
{
    int fd = sealed(seal, reopen);
    int locked = seal == F_SEAL_WRITE || seal == F_SEAL_FUTURE_WRITE;
    int punch = FALLOC_FL_KEEP_SIZE | FALLOC_FL_PUNCH_HOLE;
    struct utsname host = {0};
    CHECK_RET(uname(&host), 0, "identify keep-size support");
    int error = strstr(host.domainname, "StarryOS") ? EOPNOTSUPP : seal == F_SEAL_GROW ? EPERM : 0;
    long rc = syscall(SYS_fallocate, fd, FALLOC_FL_KEEP_SIZE, 0L, 4096L);
    CHECK(error ? rc == -1 && errno == error : rc == 0, "keep size");
    check_content(fd, "AAAA", "keep size preserves data");
    if (locked) {
        CHECK_ERR(syscall(SYS_fallocate, fd, punch, 0L, 4096L), EPERM, "sealed punch");
        check_content(fd, "AAAA", "failed punch preserves data");
    }
    if (!locked) {
        char bytes[4];
        CHECK_RET(syscall(SYS_fallocate, fd, punch, 0L, 4L), 0, "punch within size");
        CHECK(do_pread64(fd, bytes, 4, 0) == 4 && !memcmp(bytes, "\0\0\0\0", 4), "hole reads zero");
        CHECK_RET(do_pwrite64(fd, "AAAA", 4, 0), 4, "restore prefix");
    }
    if (seal == F_SEAL_GROW) {
        CHECK_ERR(syscall(SYS_fallocate, fd, 0, 0L, 4096L), EPERM, "sealed allocation");
        CHECK_ERR(ftruncate(fd, 4096), EPERM, "sealed growth");
        check_content(fd, "AAAA", "failed extension");
    } else {
        static const char expected[4096] = "AAAA";
        char got[4096];
        int other = require_fd(reopen_fd(fd, O_RDONLY));
        CHECK_RET(syscall(SYS_fallocate, fd, 0, 0L, 4096L), 0, "extend allocation");
        CHECK_RET(file_size_of(fd), 4096, "allocation size");
        CHECK(do_pread64(other, got, sizeof(got), 0) == 4096 &&
              !memcmp(got, expected, sizeof(got)), "zero extension visible on reopen");
        close(other);
        CHECK_RET(ftruncate(fd, 8192), 0, "extend by truncate");
    }
    if (seal == F_SEAL_SHRINK) {
        CHECK_ERR(ftruncate(fd, 0), EPERM, "sealed shrink");
        int other = reopen_fd(fd, O_RDWR | O_TRUNC);
        CHECK(other == -1 && errno == EPERM, "sealed truncating open");
        if (other >= 0)
            close(other);
        CHECK_RET(file_size_of(fd), 8192, "preserve length");
        char buf[4];
        CHECK(do_pread64(fd, buf, 4, 0) == 4 && !memcmp(buf, "AAAA", 4), "preserve prefix");
    } else {
        CHECK_RET(ftruncate(fd, 2), 0, "shrink allowed");
        check_content(fd, "AA", "shortened prefix");
        close(require_fd(reopen_fd(fd, O_RDWR | O_TRUNC)));
        CHECK_RET(file_size_of(fd), 0, "truncated on open");
    }
    close(fd);
}

static void test_transfer(int seal, int reopen, int pos, int allowed)
{
    int src = temporary(NULL, 0), mem = make_memfd("source");
    CHECK_RET(write(src, "XQR", 3), 3, "regular source");
    CHECK_RET(write(mem, "XQR", 3), 3, "memfd source");
    for (int explicit = 0; explicit <= 1; explicit++) {
        int empty = pos == 0, p[2];
        int fd = empty ? apply_seal(make_memfd("empty"), seal, reopen && seal) : sealed(seal, reopen);
        if (!seal) {
            int ro = require_fd(reopen_fd(fd, O_RDONLY));
            close(fd);
            fd = ro;
        }
        int error = seal ? EPERM : EBADF;
        off_t offset = empty ? 1 : pos, *out = explicit ? &offset : NULL;
        seek_to(fd, pos);
        seek_to(src, 1);
        seek_to(mem, 1);
        make_pipe(p);
        CHECK_RET(write(p[1], "QRST", 4), 4, "pipe source");
        close(p[1]);
        CHECK_RET(splice(p[0], NULL, fd, out, 0, 0), 0, "empty splice");
        if (allowed) {
            CHECK_RET(splice(p[0], NULL, fd, out, 2, 0), 2, "in-range splice");
            check_content(fd, "AAQR", "splice content");
        } else {
            long rc = syscall(SYS_copy_file_range, src, NULL, fd, out, 2, 0);
            CHECK(rc == -1 && (errno == EXDEV || errno == error), "cross-filesystem copy");
            cursor(src, 1);
            CHECK_ERR(syscall(SYS_copy_file_range, mem, NULL, fd, out, 2, 0), error, "sealed copy");
            cursor(mem, 1);
            CHECK_ERR(splice(p[0], NULL, fd, out, 2, 0), error, "sealed splice");
            char buf[4];
            CHECK(read(p[0], buf, 4) == 4 && !memcmp(buf, "QRST", 4), "pipe intact");
            check_content(fd, empty ? "" : "AAAA", "transfer denied");
        }
        close(p[0]);
        CHECK_RET(offset, empty ? 1 : pos + (explicit && allowed ? 2 : 0), "explicit offset");
        cursor(fd, pos + (!explicit && allowed ? 2 : 0));
        CHECK_RET(file_size_of(fd), empty ? 0 : 4, "transfer size");
        close(fd);
    }
    if (!pos) {
        close(mem);
        close(src);
        return;
    }
    int fd = sealed(seal, reopen);
    seek_to(fd, pos);
    if (allowed)
        CHECK_RET(sendfile(fd, src, NULL, 2), 2, "in-range sendfile");
    else
        CHECK_ERR(sendfile(fd, src, NULL, 2), EPERM, "sealed sendfile");
    cursor(fd, pos + (allowed ? 2 : 0));
    check_content(fd, allowed ? "AAQR" : "AAAA", "sendfile content");
    close(fd);
    close(mem);
    close(src);
}

static void test_permissions(void)
{
    int fd = sealed(F_SEAL_GROW, 0);
    for (int path = 0; path <= 1; path++) {
        int dst = require_fd(reopen_fd(fd, path ? O_PATH : O_RDONLY)), p[2];
        CHECK_ERR(ftruncate(dst, 0), path ? EBADF : EINVAL, "truncate mode");
        CHECK_ERR(write(dst, "", 0), EBADF, "empty write mode");
        if (path)
            CHECK_ERR(fcntl(dst, F_GET_SEALS), EBADF, "path seals");
        else
            CHECK_RET(fcntl(dst, F_GET_SEALS), F_SEAL_GROW, "read seals");
        CHECK_ERR(fcntl(dst, F_ADD_SEALS, F_SEAL_WRITE), path ? EBADF : EPERM, "add mode");
        make_pipe(p);
        CHECK_RET(write(p[1], "X", 1), 1, "pipe data");
        close(p[1]);
        CHECK_ERR(splice(p[0], NULL, dst, NULL, 1, 0), EBADF, "splice mode");
        close(p[0]);
        close(dst);
    }
    close(fd);
    fd = make_memfd("empty");
    CHECK_RET(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK), 0, "seal empty");
    close(require_fd(reopen_fd(fd, O_RDWR | O_TRUNC)));
    CHECK_RET(file_size_of(fd), 0, "no shrink");
    close(fd);
}

static void test_seals(void)
{
    const struct { int seal, pos, allowed; } cases[] = {
        { F_SEAL_WRITE, 4, 0 }, { F_SEAL_WRITE, 2, 0 }, { F_SEAL_FUTURE_WRITE, 2, 0 },
        { F_SEAL_GROW, 4, 0 }, { F_SEAL_GROW, 3, 0 }, { F_SEAL_GROW, 2, 1 },
        { F_SEAL_SHRINK, 2, 1 }, { F_SEAL_SEAL, 2, 1 },
    };
    test_permissions();
    test_transfer(0, 1, 0, 0);
    for (int reopen = 0; reopen <= 1; reopen++) {
        for (size_t i = 0; i < COUNT(cases); i++) {
            int seal = cases[i].seal;
            test_writes(seal, reopen, cases[i].pos, cases[i].allowed);
            test_transfer(seal, reopen, cases[i].pos, cases[i].allowed);
            if (cases[i].pos == 4 || seal == F_SEAL_SHRINK || seal == F_SEAL_FUTURE_WRITE)
                test_resize(seal, reopen);
        }
        int fd = sealed(F_SEAL_SEAL, reopen);
        CHECK_ERR(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE), EPERM, "seal set frozen");
        close(fd);
        test_transfer(F_SEAL_WRITE, reopen, 0, 0);
        test_transfer(F_SEAL_GROW, reopen, 0, 0);
        test_pages(reopen);
        test_sealed_append(reopen);
    }
}

/* 4. Cache Limit & Bounded Concurrency */

static void test_cache_limit(void)
{
    const off_t limit = 1LL << 44;
    int fd = make_memfd("limit");
    char byte;
    CHECK_RET(do_pread64(fd, &byte, 1, limit), 0, "16 TiB 处读返回 EOF");
    int rc = ftruncate(fd, limit + 4096);
    if (rc == -1 && errno == EFBIG) {
        CHECK_ERR(do_pwrite64(fd, "x", 1, limit), EFBIG, "16 TiB 处写拒绝扩容");
        CHECK_ERR(do_pwrite64(fd, "x", 1, INT64_MAX - 4096), EFBIG, "极大偏移写拒绝扩容");
        CHECK_RET(file_size_of(fd), 0, "越界写保留文件长度");
    } else {
        CHECK_RET(rc, 0, "支持更大稀疏文件的主机成功扩容");
        CHECK_RET(file_size_of(fd), limit + 4096, "稀疏文件长度正确");
        CHECK(do_pread64(fd, &byte, 1, limit) == 1 && byte == 0, "扩容后稀疏区域读零");
    }
    close(fd);
}

static void join_worker(pthread_t thread)
{
    struct timespec deadline;
    if (clock_gettime(CLOCK_REALTIME, &deadline) != 0)
        exit(EXIT_FAILURE);
    deadline.tv_sec += 15;
    int err = pthread_timedjoin_np(thread, NULL, &deadline);
    if (err != 0) {
        fprintf(stderr, "pthread_timedjoin_np: %s\n", strerror(err));
        exit(EXIT_FAILURE);
    }
}

struct start_gate {
    pthread_mutex_t lock;
    pthread_cond_t cond;
    int ready, go;
};

enum task { APPEND_A, APPEND_B, FORCE, OVERRIDE, TOGGLE, WRITER, SHARED, PLAIN,
            OVERWRITE, EXTEND, ALLOCATE, SEAL };

struct race {
    struct start_gate gate;
    int fd, peer, seal;
    atomic_int sealed;
    off_t size;
    char byte;
};

struct worker {
    struct race *race;
    enum task task;
    int failed;
};

static long mutate(int fd, enum task task, int i)
{
    struct iovec v = { "g", 1 };
    if (task == OVERWRITE)
        return do_pwrite64(fd, (i & 1) ? "w" : "z", 1, 0);
    if (task == ALLOCATE)
        return syscall(SYS_fallocate, fd, 0, 0L, 5L + i);
    return do_pwritev2(fd, &v, 1, 0, RWF_APPEND);
}

static int perform(struct race *r, enum task task)
{
    int fd = r->fd;
    struct iovec a = { "a", 1 }, x = { "x", 1 };
    if (task == SEAL) {
        if (fcntl(fd, F_ADD_SEALS, r->seal))
            return 1;
        atomic_store(&r->sealed, 1);
        r->size = file_size_of(fd);
        return do_pread64(fd, &r->byte, 1, 0) != 1;
    }
    int count = task >= OVERWRITE ? 5000 : task >= WRITER ? 64 : 200;
    for (int i = 0; i < count; i++) {
        int ok;
        switch (task) {
        case APPEND_A: case APPEND_B:
            ok = do_pwrite64(fd, task == APPEND_A ? "A" : "B", 1, 0) == 1;
            break;
        case FORCE: case OVERRIDE:
            ok = do_pwritev2(fd, task == FORCE ? &a : &x, 1, 0,
                             task == FORCE ? RWF_APPEND : RWF_NOAPPEND) == 1;
            break;
        case TOGGLE:
            ok = !fcntl(fd, F_SETFL, (i & 1) ? O_APPEND : 0);
            break;
        case WRITER:
            ok = !fcntl(fd, F_SETFL, 0) && !fcntl(fd, F_SETFL, O_APPEND) && write(fd, "w", 1) == 1;
            break;
        case SHARED:
            ok = do_pwritev2(r->peer, &a, 1, 0, RWF_APPEND) == 1 &&
                 do_pwritev2(r->peer, &x, 1, 0, RWF_NOAPPEND) == 1;
            break;
        case PLAIN:
            ok = !(fcntl(r->peer, F_GETFL) & O_APPEND) && write(r->peer, "x", 1) == 1;
            break;
        default: {
            int sealed = atomic_load(&r->sealed);
            long rc = mutate(fd, task, i);
            if (rc == -1 && errno == EPERM)
                return 0;
            ok = !sealed && rc == (task == ALLOCATE ? 0 : 1);
        }
        }
        if (!ok)
            return 1;
    }
    return 0;
}

static void *worker_main(void *arg)
{
    struct worker *w = arg;
    struct start_gate *g = &w->race->gate;
    pthread_mutex_lock(&g->lock);
    if (++g->ready == g->go)
        pthread_cond_broadcast(&g->cond);
    while (g->ready < g->go)
        pthread_cond_wait(&g->cond, &g->lock);
    pthread_mutex_unlock(&g->lock);
    w->failed = perform(w->race, w->task);
    return NULL;
}

static void run_race(struct race *r, enum task first, enum task second)
{
    int n = first == FORCE ? 3 : 2;
    struct worker workers[] = { { r, first, 0 }, { r, second, 0 }, { r, TOGGLE, 0 } };
    pthread_t threads[3];
    struct start_gate *g = &r->gate;
    g->go = n;
    g->ready = 0;
    if (pthread_mutex_init(&g->lock, NULL) || pthread_cond_init(&g->cond, NULL))
        exit(EXIT_FAILURE);
    for (int i = 0; i < n; i++)
        if (pthread_create(&threads[i], NULL, worker_main, &workers[i]))
            exit(EXIT_FAILURE);
    for (int i = 0; i < n; i++) {
        join_worker(threads[i]);
        CHECK(!workers[i].failed, "worker results");
    }
    CHECK_CLEANUP(!pthread_cond_destroy(&g->cond), "destroy condition");
    CHECK_CLEANUP(!pthread_mutex_destroy(&g->lock), "destroy mutex");
}

static int occurrences(const char *data, int n, char c)
{
    int count = 0;
    for (int i = 0; i < n; i++)
        count += data[i] == c;
    return count;
}

static void test_races(void)
{
    char data[400] = {0};
    struct race r = { .fd = temporary(NULL, 0) };
    CHECK_RET(fcntl(r.fd, F_SETFL, O_APPEND), 0, "enable append");
    run_race(&r, APPEND_A, APPEND_B);
    CHECK_RET(file_size_of(r.fd), 400, "append size");
    CHECK_RET(do_pread64(r.fd, data, 400, 0), 400, "read appends");
    CHECK(occurrences(data, 400, 'A') == 200 && occurrences(data, 400, 'B') == 200, "both writers");
    cursor(r.fd, 0);
    close(r.fd);
    r.fd = temporary(NULL, 0);
    CHECK_RET(write(r.fd, "ABCD", 4), 4, "seed flags race");
    run_race(&r, FORCE, OVERRIDE);
    CHECK_RET(file_size_of(r.fd), 204, "only forced appends grow");
    CHECK(do_pread64(r.fd, data, 400, 0) == 204 && !memcmp(data, "xBCD", 4) &&
          occurrences(data + 4, 200, 'a') == 200, "three-way flag race");
    cursor(r.fd, 4);
    close(r.fd);
    for (int shared = 0; shared <= 1; shared++) {
        r.fd = temporary(shared ? NULL : &r.peer, O_RDWR);
        if (shared)
            r.peer = require_fd(dup(r.fd));
        CHECK_RET(ftruncate(r.fd, 64), 0, "reserve prefix");
        run_race(&r, WRITER, shared ? SHARED : PLAIN);
        CHECK((fcntl(r.peer, F_GETFL) & O_APPEND) == shared * O_APPEND, "description flags");
        int n = (2 + shared) * 64;
        CHECK_RET(file_size_of(r.fd), n, "description size");
        CHECK_RET(do_pread64(r.fd, data, 400, 0), n, "description data");
        CHECK(occurrences(data, 64, 'x') == (shared ? 1 : 64) &&
              occurrences(data + 64, n - 64, 'w') == 64 &&
              occurrences(data + 64, n - 64, 'a') == shared * 64, "append and overwrite counts");
        off_t pos = lseek(r.fd, 0, SEEK_CUR);
        CHECK(pos > 0 && pos <= n && data[pos - 1] == 'w', "writer cursor");
        cursor(r.peer, shared ? pos : 64);
        close(r.peer);
        close(r.fd);
    }
    for (int task = OVERWRITE; task <= ALLOCATE; task++) {
        r.fd = make_memfd("race");
        r.seal = task == OVERWRITE ? F_SEAL_WRITE : F_SEAL_GROW;
        atomic_store(&r.sealed, 0);
        CHECK_RET(write(r.fd, "AAAA", 4), 4, "seed seal race");
        if (task == OVERWRITE)
            CHECK_RET(ftruncate(r.fd, 4096), 0, "prepare overwrite");
        run_race(&r, task, SEAL);
        CHECK_ERR(mutate(r.fd, task, 5000), EPERM, "post-seal mutation");
        CHECK(r.size >= 4 && file_size_of(r.fd) == r.size, "stable sealed size");
        CHECK(do_pread64(r.fd, data, 1, 0) == 1 && data[0] == r.byte, "stable sealed byte");
        close(r.fd);
    }
}

struct splice_job {
    int in;
    int out;
    _Atomic int tid;
    ssize_t result;
};

static void *splice_worker(void *arg)
{
    struct splice_job *j = arg;
    atomic_store(&j->tid, (int)syscall(SYS_gettid));
    j->result = splice(j->in, NULL, j->out, NULL, 4096, 0);
    return NULL;
}

static void wait_thread_sleeping(_Atomic int *tid_slot)
{
    struct timespec start, now;
    char path[64], buf[1024];
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
        exit(EXIT_FAILURE);
    for (;; sched_yield()) {
        int tid = atomic_load(tid_slot);
        if (tid > 0) {
            snprintf(path, sizeof(path), "/proc/self/task/%d/status", tid);
            int fd = require_fd(open(path, O_RDONLY));
            ssize_t n = read(fd, buf, sizeof(buf) - 1);
            close(fd);
            if (n > 0) {
                buf[n] = 0;
                if (strstr(buf, "State:\tS") != NULL)
                    return;
            }
        }
        if (clock_gettime(CLOCK_MONOTONIC, &now) != 0 ||
            now.tv_sec - start.tv_sec >= 15 + (now.tv_nsec < start.tv_nsec)) {
            fprintf(stderr, "wait_thread_sleeping timed out for tid=%d\n", tid);
            exit(EXIT_FAILURE);
        }
    }
}

static void test_pipe_splice(void)
{
    int a[2], b[2];
    char data[4096];
    make_pipe(a);
    make_pipe(b);
    CHECK_RET(fcntl(a[0], F_SETPIPE_SZ, 4096), 4096, "size pipe A");
    CHECK_RET(fcntl(b[0], F_SETPIPE_SZ, 4096), 4096, "size pipe B");
    CHECK_RET(write(a[1], memset(data, 'A', sizeof(data)), sizeof(data)), 4096, "fill pipe A");
    CHECK_RET(write(b[1], memset(data, 'B', sizeof(data)), sizeof(data)), 4096, "fill pipe B");

    struct splice_job jobs[] = {
        { a[0], b[1], 0, 0 },
        { b[0], a[1], 0, 0 },
    };
    pthread_t threads[2];
    if (pthread_create(&threads[0], NULL, splice_worker, &jobs[0]) ||
        pthread_create(&threads[1], NULL, splice_worker, &jobs[1]))
        exit(EXIT_FAILURE);
    wait_thread_sleeping(&jobs[0].tid);
    wait_thread_sleeping(&jobs[1].tid);
    struct pollfd fds[] = { { a[0], POLLIN, 0 }, { b[0], POLLIN, 0 } };
    int ready = poll(fds, 2, 0);
    CHECK(ready == 2 && (fds[0].revents & fds[1].revents & POLLIN), "both readable");
    if (ready == 2) {
        CHECK(read(a[0], data, sizeof(data)) == 4096 && occurrences(data, 4096, 'A') == 4096,
              "drain A");
    }
    join_worker(threads[0]);
    join_worker(threads[1]);
    CHECK(jobs[0].result == 4096 && jobs[1].result == 4096, "blocking splice");
    CHECK(read(b[0], data, sizeof(data)) == 4096 && occurrences(data, 4096, 'B') == 4096,
          "drain B");

    memset(data, 'X', sizeof(data));
    CHECK_RET(write(a[1], data, sizeof(data)), 4096, "refill A");
    CHECK_RET(write(b[1], data, sizeof(data)), 4096, "refill B");
    CHECK_ERR(splice(a[0], NULL, b[1], NULL, 4096, SPLICE_F_NONBLOCK), EAGAIN, "full pipe");
    int fd = temporary(NULL, 0);
    CHECK_RET(write(fd, data, 16), 16, "seed file");
    seek_to(fd, 0);
    CHECK_ERR(splice(fd, NULL, b[1], NULL, 16, SPLICE_F_NONBLOCK), EAGAIN, "file to full pipe");
    cursor(fd, 0);
    close(fd);

    struct sigaction old, ignore = { .sa_handler = SIG_IGN };
    CHECK_RET(sigaction(SIGPIPE, &ignore, &old), 0, "ignore SIGPIPE");
    close(b[0]);
    CHECK_ERR(splice(a[0], NULL, b[1], NULL, 4096, 0), EPIPE, "closed reader");
    CHECK_CLEANUP(!sigaction(SIGPIPE, &old, NULL), "restore SIGPIPE");
    CHECK(read(a[0], data, sizeof(data)) == 4096 && occurrences(data, 4096, 'X') == 4096,
          "source intact");
    close(a[0]);
    close(a[1]);
    close(b[1]);
}

int main(void)
{
    TEST_START("pwrite64/pwritev2/preadv2 O_APPEND 与 RWF 标志 Linux ABI");
    test_append(temporary(NULL, 0));
    test_append(make_memfd("append"));
    test_descriptions();
    test_sync(temporary(NULL, 0));
    test_sync(make_memfd("sync"));
    test_vectors();
    test_errors();
    test_directory();
    test_special();
    test_cursor_overflow();
    test_seals();
    test_cache_limit();
    test_races();
    test_pipe_splice();
    TEST_DONE();
}
