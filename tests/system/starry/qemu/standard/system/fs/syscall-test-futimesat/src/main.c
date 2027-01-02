#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>
#include <utime.h>

#ifndef SYS_futimesat
#error "futimesat is only available on x86_64"
#endif

static long futimesat_call(int dirfd, const char *path, const struct timeval *times)
{
    return syscall(SYS_futimesat, dirfd, path, times);
}

static long utimes_call(const char *path, const struct timeval *times)
{
    return syscall(SYS_utimes, path, times);
}

static long utime_call(const char *path, const struct utimbuf *times)
{
    return syscall(SYS_utime, path, times);
}

/* Linux checks the mount's writability before ownership or write permission,
 * so a non-owner on a read-only mount must get EROFS rather than EPERM/EACCES. */
static void check_readonly_mount(void)
{
    char dir[4096];
    char file[sizeof(dir) + sizeof("/file")];
    int dir_created = 0;
    int mounted = 0;
    int fd = -1;

    if (test_workspace_path(dir, sizeof(dir), "futimesat-ro") != 0) {
        CHECK(0, "resolve read-only mountpoint path");
        goto cleanup;
    }
    if (mkdir(dir, 0755) != 0) {
        CHECK(0, "create read-only mountpoint");
        goto cleanup;
    }
    dir_created = 1;

    int mount_ok = mount("none", dir, "tmpfs", 0, NULL) == 0;
    CHECK(mount_ok, "mount tmpfs fixture");
    if (!mount_ok)
        goto cleanup;
    mounted = 1;

    snprintf(file, sizeof(file), "%s/file", dir);
    fd = open(file, O_CREAT | O_EXCL | O_RDWR, 0644);
    CHECK(fd >= 0, "create file on tmpfs fixture");
    if (fd < 0)
        goto cleanup;
    int chmod_ok = fchmod(fd, 0644) == 0;
    CHECK(chmod_ok, "set fixture mode 0644");
    CHECK_CLEANUP(close(fd) == 0, "close writable fixture file");
    fd = -1;
    if (!chmod_ok || __cleanup_failure)
        goto cleanup;

    int readonly = mount("none", dir, "tmpfs", MS_REMOUNT | MS_RDONLY, NULL) == 0;
    CHECK(readonly, "remount tmpfs fixture read-only");
    if (!readonly)
        goto cleanup;

    fd = open(file, O_RDONLY);
    CHECK(fd >= 0, "open read-only fixture file");
    if (fd < 0)
        goto cleanup;

    fflush(stdout);
    pid_t child = fork();
    CHECK(child >= 0, "fork read-only check child");
    if (child == 0) {
        if (setuid(1000) != 0) {
            CHECK(0, "setuid(1000) for read-only check");
            fflush(stdout);
            _exit(STARRY_TEST_STATUS_FAIL);
        }
        struct timeval other[2] = {{7000, 0}, {8000, 0}};
        errno = 0;
        int explicit_erofs = futimesat_call(fd, NULL, other) == -1 && errno == EROFS;
        errno = 0;
        int now_erofs = futimesat_call(fd, NULL, NULL) == -1 && errno == EROFS;
        CHECK(explicit_erofs, "non-owner on read-only mount gets EROFS for explicit times");
        CHECK(now_erofs, "non-owner on read-only mount gets EROFS for NULL times");
        int ok = explicit_erofs && now_erofs;
        fflush(stdout);
        _exit(ok ? STARRY_TEST_STATUS_PASS : STARRY_TEST_STATUS_FAIL);
    }
    int status = 0;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    CHECK_CLEANUP(waited == child, "reap read-only check child");
    CHECK(waited == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == STARRY_TEST_STATUS_PASS,
          "read-only mount rejects non-owner with EROFS");

cleanup:
    if (fd >= 0)
        CHECK_CLEANUP(close(fd) == 0, "close read-only fixture");
    if (mounted)
        CHECK_CLEANUP(umount(dir) == 0, "unmount read-only fixture");
    if (dir_created)
        CHECK_CLEANUP(rmdir(dir) == 0, "remove read-only mountpoint");
}

/* futimesat resolves a relative path against dirfd, unlike utimes. */
static void check_dirfd_relative(void)
{
    char dir[4096];
    int dir_created = 0;
    int dirfd = -1;
    int filefd = -1;
    int file_created = 0;

    if (test_workspace_path(dir, sizeof(dir), "futimesat-dir") != 0) {
        CHECK(0, "resolve dirfd fixture directory");
        goto cleanup;
    }
    if (mkdir(dir, 0755) != 0) {
        CHECK(0, "create dirfd fixture directory");
        goto cleanup;
    }
    dir_created = 1;
    dirfd = open(dir, O_RDONLY | O_DIRECTORY);
    CHECK(dirfd >= 0, "open dirfd fixture directory");
    if (dirfd < 0)
        goto cleanup;

    filefd = openat(dirfd, "relative-file", O_CREAT | O_EXCL | O_RDWR, 0644);
    CHECK(filefd >= 0, "create relative fixture file");
    if (filefd < 0)
        goto cleanup;
    file_created = 1;
    CHECK_CLEANUP(close(filefd) == 0, "close relative fixture file");
    filefd = -1;

    struct timeval rel[2] = {{1100, 222222}, {3300, 444444}};
    CHECK_RET(futimesat_call(dirfd, "relative-file", rel), 0,
              "futimesat with dirfd and relative path");
    struct stat st;
    CHECK_RET(fstatat(dirfd, "relative-file", &st, 0), 0, "fstatat relative fixture");
    CHECK(st.st_atim.tv_sec == 1100 && st.st_atim.tv_nsec == 222222000L,
          "relative path atime matches");
    CHECK(st.st_mtim.tv_sec == 3300 && st.st_mtim.tv_nsec == 444444000L,
          "relative path mtime matches");

cleanup:
    if (filefd >= 0)
        CHECK_CLEANUP(close(filefd) == 0, "close relative fixture file");
    if (file_created && dirfd >= 0)
        CHECK_CLEANUP(unlinkat(dirfd, "relative-file", 0) == 0,
                      "unlink relative fixture file");
    if (dirfd >= 0)
        CHECK_CLEANUP(close(dirfd) == 0, "close dirfd fixture directory");
    if (dir_created)
        CHECK_CLEANUP(rmdir(dir) == 0, "remove dirfd fixture directory");
}

/* utimes shares the timeval loading and path resolution with futimesat;
 * check their error ordering and the shared PATH_MAX limit together. */
static void check_utimes_parity(const char *path, const char *missing)
{
    struct timeval tv[2] = {{4100, 123456}, {4200, 654321}};
    struct stat st;
    CHECK_RET(utimes_call(path, tv), 0, "utimes sets times by path");
    CHECK_RET(stat(path, &st), 0, "stat after utimes");
    CHECK(st.st_atim.tv_sec == 4100 && st.st_atim.tv_nsec == 123456000L,
          "utimes atime matches microseconds");
    CHECK(st.st_mtim.tv_sec == 4200 && st.st_mtim.tv_nsec == 654321000L,
          "utimes mtime matches microseconds");

    struct timeval neg[2] = {{1, -1}, {1, 0}};
    CHECK_ERR(utimes_call(path, neg), EINVAL, "utimes rejects negative tv_usec");
    struct timeval big[2] = {{1, 1000000}, {1, 0}};
    CHECK_ERR(utimes_call(missing, big), EINVAL, "utimes validates tv_usec before path lookup");
    CHECK_ERR(utimes_call(path, (const struct timeval *)1), EFAULT,
              "utimes rejects bad times pointer");
    CHECK_ERR(futimesat_call(AT_FDCWD, path, (const struct timeval *)1), EFAULT,
              "futimesat rejects bad times pointer");
    CHECK_RET(utimes_call(path, NULL), 0, "utimes NULL times uses current time");
    CHECK_RET(utime_call(path, NULL), 0, "utime NULL times still works");
    CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, path, NULL, 0), 0,
              "utimensat NULL times still works");

    const char *null_path = NULL;
    CHECK_ERR(utimes_call(null_path, tv), EFAULT, "utimes NULL path returns EFAULT");
    CHECK_ERR(utimes_call("", tv), ENOENT, "utimes empty path returns ENOENT");
    CHECK_ERR(futimesat_call(AT_FDCWD, "", tv), ENOENT,
              "futimesat empty path returns ENOENT");

    char long_path[4097];
    memset(long_path, 'a', sizeof(long_path) - 1);
    long_path[sizeof(long_path) - 1] = '\0';
    CHECK_ERR(utimes_call(long_path, tv), ENAMETOOLONG, "utimes rejects overlong path");
    CHECK_ERR(futimesat_call(AT_FDCWD, long_path, tv), ENAMETOOLONG,
              "futimesat rejects overlong path");
    CHECK_ERR(utime_call(long_path, NULL), ENAMETOOLONG, "utime rejects overlong path");
    CHECK_ERR(syscall(SYS_utimensat, AT_FDCWD, long_path, NULL, 0), ENAMETOOLONG,
              "utimensat rejects overlong path");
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
    struct timeval negative_sec[2] = {{-1, 0}, {-2, 250000}};
    CHECK_RET(futimesat_call(AT_FDCWD, path, negative_sec), 0,
              "accept negative tv_sec");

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
    fflush(stdout);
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

    check_readonly_mount();
    check_dirfd_relative();
    check_utimes_parity(path, missing);

cleanup:
    if (fd >= 0) {
        CHECK_CLEANUP(close(fd) == 0, "close fixture");
        CHECK_CLEANUP(unlink(path) == 0, "unlink owned fixture");
    }
    TEST_DONE();
}
