#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static int passed;
static int failed;

static void check(int condition, const char *message)
{
    if (condition) {
        ++passed;
        printf("PASS: %s\n", message);
    } else {
        ++failed;
        printf("FAIL: %s\n", message);
    }
}

static ssize_t raw_readlinkat(int dirfd, const char *path, char *buf, size_t bufsiz)
{
    errno = 0;
    return syscall(SYS_readlinkat, dirfd, path, buf, bufsiz);
}

static void expect_readlinkat_error(int dirfd, const char *path, char *buf,
                                  size_t size, int expected_errno, const char *message)
{
    ssize_t result = raw_readlinkat(dirfd, path, buf, size);
    int actual_errno = errno;
    if (result != -1 || actual_errno != expected_errno) {
        printf("DETAIL: %s: result=%zd errno=%d expected_errno=%d\n",
               message, result, actual_errno, expected_errno);
    }
    check(result == -1 && actual_errno == expected_errno, message);
}

static void expect_target(int dirfd, const char *path, const char *target,
                          const char *message)
{
    char buf[64];
    size_t length = strlen(target);
    if (length >= sizeof(buf)) {
        check(0, "fixture target fits the readlink destination");
        return;
    }
    memset(buf, 0x5a, sizeof(buf));
    ssize_t result = raw_readlinkat(dirfd, path, buf, sizeof(buf));
    check(result == (ssize_t)length && memcmp(buf, target, length) == 0 &&
          buf[length] == 0x5a, message);
}

int main(void)
{
    const char *link_path = "/tmp/bug_readlinkat_zero_size_link";
    const char *file_path = "/tmp/bug_readlinkat_zero_size_file";
    const char *target = "readlinkat-zero-target";
    const char *missing_path = "/tmp/bug_readlinkat_missing";
    char buf[64];
    char *bad_buf = (char *)(uintptr_t)1;
    int link_fd = -1;
    int regular_fd = -1;
    int directory_fd = -1;

    unlink(link_path);
    unlink(file_path);
    unlink(missing_path);

    int fd = open(file_path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    check(fd >= 0, "create regular file fixture");
    if (fd >= 0) {
        check(write(fd, "x", 1) == 1, "write regular file fixture");
        check(close(fd) == 0, "close regular file fixture");
    }

    check(symlink(target, link_path) == 0, "create symlink fixture");

    memset(buf, 0x5a, sizeof(buf));
    ssize_t ret = raw_readlinkat(AT_FDCWD, link_path, buf, 0);
    check(ret == -1 && errno == EINVAL, "readlinkat symlink with size 0 fails EINVAL");
    check(buf[0] == 0x5a, "size 0 readlinkat leaves destination buffer unchanged");

    ret = raw_readlinkat(AT_FDCWD, link_path, NULL, 0);
    check(ret == -1 && errno == EINVAL, "readlinkat NULL buffer with size 0 fails EINVAL");

    memset(buf, 0, sizeof(buf));
    ret = raw_readlinkat(AT_FDCWD, link_path, buf, 4);
    check(ret == 4, "readlinkat truncates to caller buffer size");
    check(memcmp(buf, target, 4) == 0, "truncated readlinkat bytes match target prefix");

    memset(buf, 0, sizeof(buf));
    ret = raw_readlinkat(AT_FDCWD, link_path, buf, sizeof(buf));
    check(ret == (ssize_t)strlen(target), "readlinkat full-size return is target length");
    if (ret > 0 && ret < (ssize_t)sizeof(buf)) {
        buf[ret] = '\0';
        check(strcmp(buf, target) == 0, "readlinkat full-size bytes match target");
    } else {
        check(0, "readlinkat full-size bytes match target");
    }

    ret = raw_readlinkat(AT_FDCWD, file_path, buf, sizeof(buf));
    check(ret == -1 && errno == EINVAL, "readlinkat regular file fails EINVAL");

    link_fd = open(link_path, O_PATH | O_NOFOLLOW | O_CLOEXEC);
    check(link_fd >= 0, "open symlink itself with O_PATH and O_NOFOLLOW");
    regular_fd = open(file_path, O_PATH | O_CLOEXEC);
    check(regular_fd >= 0, "open ordinary file with O_PATH");
    directory_fd = open("/tmp", O_PATH | O_DIRECTORY | O_CLOEXEC);
    check(directory_fd >= 0, "open directory for relative pathname lookup");
    if (link_fd < 0 || regular_fd < 0 || directory_fd < 0) {
        goto cleanup;
    }

    expect_target(directory_fd, strrchr(link_path, '/') + 1, target,
                  "directory fd resolves a relative link without following it");
    expect_target(-1, link_path, target,
                  "absolute pathname ignores an invalid directory fd");
    expect_target(link_fd, "", target,
                  "empty pathname reads the opened O_PATH symlink itself");

    expect_readlinkat_error(-1, "", buf, sizeof(buf), EBADF,
                           "empty pathname validates the actual file descriptor");
    expect_readlinkat_error(link_fd, "child", buf, sizeof(buf), ENOTDIR,
                           "nonempty relative pathname still requires a directory fd");
    expect_readlinkat_error(regular_fd, "", buf, sizeof(buf), ENOENT,
                           "empty pathname on an ordinary file returns ENOENT");
    expect_readlinkat_error(directory_fd, "", buf, sizeof(buf), ENOENT,
                           "empty pathname on a directory returns ENOENT");
    expect_readlinkat_error(AT_FDCWD, "", buf, sizeof(buf), ENOENT,
                           "empty pathname on the current directory returns ENOENT");

    expect_readlinkat_error(-1, NULL, bad_buf, 0, EINVAL,
                           "zero size wins over invalid pathname fd and destination");
    expect_readlinkat_error(-1, NULL, buf, sizeof(buf), EFAULT,
                           "invalid pathname wins over invalid directory fd");
    expect_readlinkat_error(-1, "relative-link", bad_buf, sizeof(buf), EBADF,
                           "relative lookup failure wins over invalid destination");
    expect_readlinkat_error(-1, link_path, bad_buf, sizeof(buf), EFAULT,
                           "absolute lookup ignores bad fd before copying destination");
    expect_readlinkat_error(link_fd, "", bad_buf, sizeof(buf), EFAULT,
                           "opened symlink is resolved before destination fault");
    expect_readlinkat_error(regular_fd, "", bad_buf, sizeof(buf), ENOENT,
                           "empty ordinary file error wins over destination fault");
    expect_readlinkat_error(AT_FDCWD, file_path, bad_buf, sizeof(buf), EINVAL,
                           "nonempty ordinary file error wins over destination fault");
    expect_readlinkat_error(-1, missing_path, bad_buf, sizeof(buf), ENOENT,
                           "missing absolute pathname wins over destination fault");

    memset(buf, 0x5a, sizeof(buf));
    ret = raw_readlinkat(link_fd, "", buf, 4);
    check(ret == 4 && memcmp(buf, target, 4) == 0 && buf[4] == 0x5a,
          "fd-based short read copies only target bytes without a NUL terminator");

#ifdef SYS_readlink
    memset(buf, 0x5a, sizeof(buf));
    ret = syscall(SYS_readlink, link_path, buf, sizeof(buf));
    check(ret == (ssize_t)strlen(target) && memcmp(buf, target, strlen(target)) == 0 &&
          buf[strlen(target)] == 0x5a, "legacy readlink reads target without a terminator");
    errno = 0;
    ret = syscall(SYS_readlink, "", buf, sizeof(buf));
    check(ret == -1 && errno == ENOENT, "legacy readlink empty pathname returns ENOENT");
    errno = 0;
    ret = syscall(SYS_readlink, NULL, bad_buf, 0);
    check(ret == -1 && errno == EINVAL, "legacy readlink zero size wins over bad pointers");
    errno = 0;
    ret = syscall(SYS_readlink, link_path, bad_buf, sizeof(buf));
    check(ret == -1 && errno == EFAULT, "legacy readlink validates destination after lookup");
#endif

    check(unlink(link_path) == 0, "unlink symlink name while its fd remains open");
    expect_target(link_fd, "", target,
                  "opened symlink remains readable after its pathname is removed");
    expect_readlinkat_error(AT_FDCWD, link_path, buf, sizeof(buf), ENOENT,
                           "removed pathname is not used to reconstruct the open symlink");

    int closed_link_fd = link_fd;
    int close_result = close(link_fd);
    link_fd = -1;
    ret = raw_readlinkat(closed_link_fd, "", buf, sizeof(buf));
    int closed_errno = errno;
    check(close_result == 0, "close symlink descriptor");
    check(ret == -1 && closed_errno == EBADF,
          "empty pathname on the closed descriptor returns EBADF");

cleanup:
    if (link_fd >= 0) {
        check(close(link_fd) == 0, "close symlink descriptor after preparation failure");
    }
    if (regular_fd >= 0) {
        check(close(regular_fd) == 0, "close ordinary file descriptor");
    }
    if (directory_fd >= 0) {
        check(close(directory_fd) == 0, "close directory descriptor");
    }
    unlink(link_path);
    unlink(file_path);

    printf("RESULT: %d passed / %d failed\n", passed, failed);
    if (failed == 0) {
        printf("TEST PASSED\n");
        return 0;
    }
    return 1;
}
