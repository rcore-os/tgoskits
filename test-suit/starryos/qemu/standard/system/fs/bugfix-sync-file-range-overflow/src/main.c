#define _GNU_SOURCE

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <unistd.h>

int main(void)
{
    char path[] = "/tmp/test-sync-file-range-overflow-XXXXXX";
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

    // Zero flags isolate range validation from writeback behavior.
    long boundary = syscall(SYS_sync_file_range, fd, INT64_MAX - 1, (int64_t)1, 0);
    int boundary_errno = errno;
    errno = 0;
    long overflow = syscall(SYS_sync_file_range, fd, INT64_MAX, (int64_t)1, 0);
    int overflow_errno = errno;
    close(fd);

    if (boundary != 0) {
        fprintf(stderr, "Valid range ending at INT64_MAX: expected 0, got %ld (errno=%d)\n",
                boundary, boundary_errno);
        return EXIT_FAILURE;
    }
    if (overflow != -1 || overflow_errno != EINVAL) {
        fprintf(stderr, "Overflowing range: expected -1 with EINVAL, got %ld (errno=%d)\n",
                overflow, overflow_errno);
        return EXIT_FAILURE;
    }

    puts("sync_file_range accepts the maximum endpoint and rejects overflow");
    return EXIT_SUCCESS;
}
