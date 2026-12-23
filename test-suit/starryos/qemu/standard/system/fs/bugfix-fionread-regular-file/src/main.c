#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>

static int check_fionread(int fd, int expected, off_t expected_offset, const char *stage)
{
    int n = -1;
    errno = 0;
    int ret = ioctl(fd, FIONREAD, &n);
    int err = errno;
    if (ret != 0) {
        fprintf(stderr, "FIONREAD (%s): expected 0, got %d (errno=%d)\n", stage, ret, err);
        return -1;
    }
    if (n != expected) {
        fprintf(stderr, "FIONREAD (%s): expected %d bytes, got %d\n", stage, expected, n);
        return -1;
    }
    off_t off = lseek(fd, 0, SEEK_CUR);
    if (off != expected_offset) {
        fprintf(stderr, "FIONREAD (%s): expected offset %lld, got %lld\n", stage,
                (long long)expected_offset, (long long)off);
        return -1;
    }
    return 0;
}

int main(void)
{
    char path[] = "/tmp/test-fionread-regular-XXXXXX";
    int fd = mkstemp(path);
    if (fd < 0) {
        perror("mkstemp");
        return EXIT_FAILURE;
    }
    if (unlink(path) < 0) {
        perror("unlink");
        close(fd);
        return EXIT_FAILURE;
    }
    if (write(fd, "abcdefgh", 8) != 8) {
        perror("write");
        close(fd);
        return EXIT_FAILURE;
    }
    if (lseek(fd, 0, SEEK_SET) != 0) {
        perror("lseek");
        close(fd);
        return EXIT_FAILURE;
    }

    if (check_fionread(fd, 8, 0, "before read") < 0) {
        close(fd);
        return EXIT_FAILURE;
    }

    char buf[3];
    if (read(fd, buf, sizeof(buf)) != (ssize_t)sizeof(buf)) {
        perror("read");
        close(fd);
        return EXIT_FAILURE;
    }
    if (check_fionread(fd, 5, 3, "after partial read") < 0) {
        close(fd);
        return EXIT_FAILURE;
    }

    if (lseek(fd, 0, SEEK_END) != 8) {
        perror("lseek end");
        close(fd);
        return EXIT_FAILURE;
    }
    if (check_fionread(fd, 0, 8, "at EOF") < 0) {
        close(fd);
        return EXIT_FAILURE;
    }

    /* Seeking past EOF keeps the signed negative difference, truncated to 32 bits. */
    off_t past = 10;
    if (lseek(fd, past, SEEK_SET) != past) {
        perror("lseek past EOF");
        close(fd);
        return EXIT_FAILURE;
    }
    if (check_fionread(fd, -2, past, "past EOF") < 0) {
        close(fd);
        return EXIT_FAILURE;
    }
    close(fd);

    /* A pipe keeps its own byte-count semantics. */
    int p[2];
    if (pipe(p) < 0) {
        perror("pipe");
        return EXIT_FAILURE;
    }
    if (write(p[1], "xyz", 3) != 3) {
        perror("pipe write");
        close(p[0]);
        close(p[1]);
        return EXIT_FAILURE;
    }
    int n = -1;
    if (ioctl(p[0], FIONREAD, &n) != 0 || n != 3) {
        fprintf(stderr, "pipe FIONREAD: expected 3, got %d\n", n);
        close(p[0]);
        close(p[1]);
        return EXIT_FAILURE;
    }
    close(p[0]);
    close(p[1]);

    puts("FIONREAD reports regular file bytes remaining without moving the offset");
    return EXIT_SUCCESS;
}
