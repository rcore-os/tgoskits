#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

enum { BUF_SIZE = 64, FILL_BYTE = 0x5a };
static const char target[] = "readlinkat-target";
static int passed;
static int failed;

static void expect_result(const char *scenario, long ret, int error,
                          const char *buf, int expected_errno)
{
    char expected[BUF_SIZE];
    memset(expected, FILL_BYTE, sizeof(expected));
    long expected_ret = -1;
    if (expected_errno == 0) {
        expected_ret = sizeof(target) - 1;
        memcpy(expected, target, sizeof(target) - 1);
    }

    int bytes_match = memcmp(buf, expected, sizeof(expected)) == 0;
    if (ret == expected_ret && (expected_errno == 0 || error == expected_errno) &&
        bytes_match) {
        ++passed;
        printf("PASS: %s\n", scenario);
        return;
    }
    ++failed;
    fprintf(stderr, "FAIL: %s: ret=%ld (expected %ld), errno=%d (expected %d), buffer %s\n",
            scenario, ret, expected_ret, error, expected_errno,
            bytes_match ? "matches" : "differs");
}

static void check_readlinkat(const char *scenario, int dirfd, const char *path,
                             int expected_errno)
{
    char buf[BUF_SIZE];
    memset(buf, FILL_BYTE, sizeof(buf));
    errno = 0;
    long ret = syscall(SYS_readlinkat, dirfd, path, buf, sizeof(buf));
    expect_result(scenario, ret, errno, buf, expected_errno);
}

int main(void)
{
    char dir[] = "/tmp/starry-readlinkat-XXXXXX";
    if (mkdtemp(dir) == NULL) {
        perror("mkdtemp readlinkat fixture");
        return 1;
    }

    int status = 1;
    int filefd = -1;
    int linkfd = -1;
    int dirfd = open(dir, O_RDONLY | O_DIRECTORY);
    if (dirfd < 0) {
        perror("open readlinkat fixture directory");
        goto cleanup;
    }
    filefd = openat(dirfd, "file", O_CREAT | O_EXCL | O_RDWR, 0600);
    if (filefd < 0) {
        perror("create readlinkat fixture file");
        goto cleanup;
    }
    if (symlinkat(target, dirfd, "link") < 0) {
        perror("create readlinkat fixture symlink");
        goto cleanup;
    }
    linkfd = openat(dirfd, "link", O_PATH | O_NOFOLLOW);
    if (linkfd < 0) {
        perror("open readlinkat fixture symlink");
        goto cleanup;
    }

    char linkpath[sizeof(dir) + sizeof("/link") - 1];
    snprintf(linkpath, sizeof(linkpath), "%s/link", dir);
    check_readlinkat("absolute path ignores invalid dirfd", -1, linkpath, 0);
    check_readlinkat("absolute path ignores regular file dirfd", filefd, linkpath, 0);
    check_readlinkat("relative path starts at directory fd", dirfd, "link", 0);
    check_readlinkat("relative path rejects invalid dirfd", -1, "link", EBADF);
    check_readlinkat("relative path rejects regular file dirfd", filefd, "link", ENOTDIR);

    check_readlinkat("empty path reads O_PATH symlink", linkfd, "", 0);
    check_readlinkat("empty path on directory fd returns ENOENT", dirfd, "", ENOENT);
    check_readlinkat("empty path on AT_FDCWD returns ENOENT", AT_FDCWD, "", ENOENT);
    check_readlinkat("empty path on regular file fd returns ENOENT", filefd, "", ENOENT);
    check_readlinkat("empty path rejects invalid dirfd", -1, "", EBADF);
    check_readlinkat("NULL path on O_PATH symlink returns EFAULT", linkfd, NULL, EFAULT);

#ifdef SYS_readlink
    char buf[BUF_SIZE];
    memset(buf, FILL_BYTE, sizeof(buf));
    errno = 0;
    long ret = syscall(SYS_readlink, "", buf, sizeof(buf));
    expect_result("legacy readlink with empty path returns ENOENT", ret, errno, buf, ENOENT);
#endif

    status = failed != 0;
cleanup:
    if (linkfd >= 0) {
        close(linkfd);
    }
    if (filefd >= 0) {
        close(filefd);
    }
    if (dirfd >= 0) {
        if (unlinkat(dirfd, "link", 0) < 0 && errno != ENOENT) {
            perror("remove readlinkat fixture symlink");
            status = 1;
        }
        if (unlinkat(dirfd, "file", 0) < 0 && errno != ENOENT) {
            perror("remove readlinkat fixture file");
            status = 1;
        }
        close(dirfd);
    }
    if (rmdir(dir) < 0) {
        perror("remove readlinkat fixture directory");
        status = 1;
    }
    printf("RESULT: %d passed / %d failed\n", passed, failed);
    if (status == 0) {
        puts("TEST PASSED");
    }
    return status;
}
