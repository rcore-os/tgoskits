#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_futimesat
int main(void)
{
    printf("  SKIP | SYS_futimesat is not defined on this architecture\n");
    return STARRY_TEST_STATUS_PASS;
}
#else

static long futimesat_call(int dirfd, const char *path, const struct timeval *times)
{
    return syscall(SYS_futimesat, dirfd, path, times);
}

int main(void)
{
    TEST_START("futimesat syscall semantics");

    char path[4096];
    char missing[4096];
    int fd = -1;
    int path_result;
    CHECK_RET((path_result = test_workspace_path(path, sizeof(path), "futimesat-file")), 0,
              "resolve futimesat fixture path");
    if (path_result != 0)
        goto cleanup;
    int missing_result;
    CHECK_RET((missing_result = test_workspace_path(missing, sizeof(missing), "futimesat-missing")), 0,
              "resolve missing fixture path");
    if (missing_result != 0)
        goto cleanup;

    fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0644);
    CHECK(fd >= 0, "create fixture file");
    if (fd < 0)
        goto cleanup;

    struct timeval tv[2] = {{1000, 123456}, {2000, 654321}};
    struct stat st;
    CHECK_RET(futimesat_call(AT_FDCWD, path, tv), 0, "set times by path");
    CHECK_RET(stat(path, &st), 0, "stat fixture");
    CHECK(st.st_atim.tv_sec == 1000 && st.st_atim.tv_nsec == 123456000L,
          "atime matches microseconds");
    CHECK(st.st_mtim.tv_sec == 2000 && st.st_mtim.tv_nsec == 654321000L,
          "mtime matches microseconds");

    struct timeval neg[2] = {{1, -1}, {1, 0}};
    CHECK_ERR(futimesat_call(AT_FDCWD, path, neg), EINVAL, "reject negative tv_usec");
    struct timeval big[2] = {{1, 1000000}, {1, 0}};
    CHECK_ERR(futimesat_call(AT_FDCWD, missing, big), EINVAL,
              "validate tv_usec before path lookup");

    CHECK_RET(futimesat_call(AT_FDCWD, path, NULL), 0, "NULL times uses current time");
    CHECK_RET(stat(path, &st), 0, "stat after NULL times");
    CHECK(st.st_mtim.tv_sec > 0, "mtime updated to current time");

    struct timeval tv2[2] = {{3000, 0}, {4000, 999999}};
    CHECK_RET(futimesat_call(fd, NULL, tv2), 0, "NULL path operates on dirfd");
    CHECK_RET(fstat(fd, &st), 0, "fstat fixture");
    CHECK(st.st_atim.tv_sec == 3000 && st.st_atim.tv_nsec == 0, "fd atime updated");
    CHECK(st.st_mtim.tv_sec == 4000 && st.st_mtim.tv_nsec == 999999000L, "fd mtime updated");

    CHECK_ERR(futimesat_call(AT_FDCWD, NULL, tv2), EFAULT,
              "AT_FDCWD with NULL path returns EFAULT");
    CHECK_ERR(futimesat_call(AT_FDCWD, missing, tv2), ENOENT, "missing path returns ENOENT");
    CHECK_ERR(futimesat_call(999, NULL, tv2), EBADF, "bad fd with NULL path returns EBADF");

    /* Run the non-owner checks in a child: setuid drops capabilities and
     * moves fsuid away from the root-owned fixture. */
    pid_t child = fork();
    CHECK(child >= 0, "fork unprivileged child");
    if (child == 0) {
        if (setuid(1000) != 0) {
            CHECK(0, "setuid(1000)");
            fflush(stdout);
            _exit(STARRY_TEST_STATUS_FAIL);
        }
        struct timeval other[2] = {{5000, 0}, {6000, 0}};
        errno = 0;
        int eperm = futimesat_call(fd, NULL, other) == -1 && errno == EPERM;
        errno = 0;
        int eacces = futimesat_call(fd, NULL, NULL) == -1 && errno == EACCES;
        CHECK(eperm, "non-owner with explicit times gets EPERM");
        CHECK(eacces, "non-owner with NULL times gets EACCES");
        int ok = eperm && eacces;
        fflush(stdout);
        _exit(ok ? STARRY_TEST_STATUS_PASS : STARRY_TEST_STATUS_FAIL);
    }
    int status = 0;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    CHECK_CLEANUP(waited == child, "reap unprivileged child");
    CHECK(waited == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == STARRY_TEST_STATUS_PASS,
          "non-owner cannot change timestamps");

cleanup:
    if (fd >= 0) {
        CHECK_CLEANUP(close(fd) == 0, "close fixture");
        CHECK_CLEANUP(unlink(path) == 0, "unlink owned fixture");
    }
    TEST_DONE();
}
#endif
