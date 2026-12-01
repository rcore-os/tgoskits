#define _GNU_SOURCE
#include <errno.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

static int check_lseek(int fd, off_t offset, int expected_errno)
{
    errno = 0;
    off_t pos = lseek(fd, offset, SEEK_SET);
    int saved_errno = errno;
    int failed = pos != (off_t)-1 || saved_errno != expected_errno;

    printf("%s: lseek(%d, %jd, SEEK_SET) returned %jd, errno=%d (expected -1, errno=%d)\n",
           failed ? "FAIL" : "PASS", fd, (intmax_t)offset, (intmax_t)pos,
           saved_errno, expected_errno);
    return failed;
}

int main(void)
{
    char path[] = "/tmp/lseek_test-XXXXXX";
    int fd = mkstemp(path);
    if (fd < 0) {
        perror("mkstemp");
        puts("TEST FAILED");
        return 1;
    }
    if (write(fd, "data", 4) != 4) {
        puts("FAIL: could not prepare four-byte file\nTEST FAILED");
        close(fd);
        unlink(path);
        return 1;
    }

    int failures = check_lseek(fd, -1, EINVAL);
    failures += check_lseek(-1, 0, EBADF);
    failures += check_lseek(-1, -1, EBADF);

    close(fd);
    unlink(path);
    puts(failures ? "TEST FAILED" : "TEST PASSED");
    return failures != 0;
}
