#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <unistd.h>

static int check_advise(int fd, int expected_errno, const char *description)
{
    errno = 0;
    long result = syscall(SYS_fadvise64, fd, (off_t)0, (off_t)0, POSIX_FADV_NORMAL);
    int actual_errno = errno;
    if (result != (expected_errno ? -1 : 0) || actual_errno != expected_errno) {
        printf("FAIL: %s (return=%ld, errno=%d, expected errno=%d)\n",
               description, result, actual_errno, expected_errno);
        return 1;
    }
    printf("PASS: %s\n", description);
    return 0;
}

static int check_path_fd(const char *path, const char *description)
{
    int fd = open(path, O_PATH | O_CLOEXEC);
    if (fd < 0) {
        perror("open(O_PATH)");
        return 1;
    }
    int failed = check_advise(fd, EBADF, description);
    close(fd);
    return failed;
}

int main(void)
{
    char path[] = "/tmp/fadvise-path-fd.XXXXXX";
    int fd = mkstemp(path);
    if (fd < 0) {
        perror("mkstemp");
        return 1;
    }
    int failed = check_advise(fd, 0, "normal file descriptor accepts advice");
    failed |= check_path_fd(path, "O_PATH file descriptor returns EBADF");
    failed |= check_path_fd("/tmp", "O_PATH directory descriptor returns EBADF");
    close(fd);
    unlink(path);

    puts(failed ? "TEST FAILED" : "TEST PASSED");
    return failed;
}
