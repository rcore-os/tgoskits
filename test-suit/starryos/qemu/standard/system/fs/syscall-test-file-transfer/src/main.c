#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

enum { PAGE_BYTES = 4096 };
static int failures;

static void check(int condition, const char *description)
{
    printf("%s: %s\n", condition ? "PASS" : "FAIL", description);
    failures += !condition;
}

/* A retry must continue after bytes transferred, including a zero-byte failure. */
static void transfer_with_backpressure(int explicit_offset, int partial)
{
    char path[] = "/tmp/file-transfer-XXXXXX";
    int input = mkstemp(path);
    int pipefd[2] = {-1, -1};
    char block[PAGE_BYTES], received[PAGE_BYTES];
    check(input >= 0, "create input file");
    if (input < 0) return;
    unlink(path);
    int pipe_ok = pipe2(pipefd, O_NONBLOCK) == 0;
    check(pipe_ok, "create nonblocking pipe");
    if (!pipe_ok) goto cleanup;

    for (int i = 0; i < 3; ++i) {
        memset(block, 'A' + i, sizeof(block));
        ssize_t written = write(input, block, sizeof(block));
        check(written == (ssize_t)sizeof(block), "prepare distinguishable input blocks");
        if (written != (ssize_t)sizeof(block)) goto cleanup;
    }
    off_t initial_position = explicit_offset ? 123 : 0;
    check(lseek(input, initial_position, SEEK_SET) == initial_position,
          "set the input file position");
    int duplicate = dup(input);
    check(duplicate >= 0, "duplicate the input open file description");
    if (duplicate < 0) goto cleanup;

    memset(block, 'X', sizeof(block));
    size_t capacity = 0;
    ssize_t n;
    while ((n = write(pipefd[1], block, sizeof(block))) > 0) {
        capacity += (size_t)n;
        if (capacity > 64U * 1024U * 1024U) break;
    }
    int full = n == -1 && errno == EAGAIN && capacity >= PAGE_BYTES;
    check(full, "fill the pipe until EAGAIN");
    if (!full) { close(duplicate); goto cleanup; }
    if (partial) {
        n = read(pipefd[0], received, sizeof(received));
        check(n == PAGE_BYTES, "leave exactly one pipe page available");
        if (n != PAGE_BYTES) { close(duplicate); goto cleanup; }
    }

    off_t position = 0;
    errno = 0;
    long transferred = syscall(SYS_sendfile, pipefd[1], input,
                               explicit_offset ? &position : NULL, 2 * PAGE_BYTES);
    int transfer_errno = errno;
    off_t after = lseek(duplicate, 0, SEEK_CUR);
    off_t committed = partial ? PAGE_BYTES : 0;
    printf("TRANSFER_RESULT: explicit=%d partial=%d ret=%ld errno=%d "
           "file_position=%lld offset=%lld\n", explicit_offset, partial,
           transferred, transfer_errno, (long long)after, (long long)position);
    check(partial ? transferred == PAGE_BYTES
                  : transferred == -1 && transfer_errno == EAGAIN,
          "report only the prefix actually transferred");
    check(after == (explicit_offset ? initial_position : committed),
          "commit the correct shared file position");
    if (explicit_offset)
        check(position == committed, "commit only transferred bytes to the explicit offset");

    size_t drained = 0;
    while ((n = read(pipefd[0], received, sizeof(received))) > 0)
        drained += (size_t)n;
    int drained_ok = n == -1 && errno == EAGAIN && drained == capacity;
    check(drained_ok, "drain the pipe before retrying");
    if (!drained_ok) { close(duplicate); goto cleanup; }
    if (partial) {
        memset(block, 'A', sizeof(block));
        check(memcmp(received, block, sizeof(block)) == 0,
              "the transferred prefix contains the first input block");
    }

    transferred = syscall(SYS_sendfile, pipefd[1], input,
                          explicit_offset ? &position : NULL, PAGE_BYTES);
    n = read(pipefd[0], received, sizeof(received));
    memset(block, partial ? 'B' : 'A', sizeof(block));
    check(transferred == PAGE_BYTES && n == PAGE_BYTES
              && memcmp(received, block, sizeof(block)) == 0,
          "retry preserves the next complete input block");
    check(lseek(duplicate, 0, SEEK_CUR)
              == (explicit_offset ? initial_position : committed + PAGE_BYTES),
          "retry updates the shared file position by transferred bytes");
    if (explicit_offset)
        check(position == committed + PAGE_BYTES, "retry advances the explicit offset");
    close(duplicate);

cleanup:
    if (pipefd[0] >= 0) close(pipefd[0]);
    if (pipefd[1] >= 0) close(pipefd[1]);
    close(input);
}

static void eof_read_metadata(void)
{
    char path[] = "/tmp/file-transfer-eof-XXXXXX";
    int input = mkstemp(path);
    int pipefd[2] = {-1, -1};
    check(input >= 0, "create empty input file");
    if (input < 0) return;
    close(input);
    input = -1;

    struct timespec times[2] = {{1000000000, 0}, {1000000000, 0}};
    int stamped = syscall(SYS_utimensat, AT_FDCWD, path, times, 0) == 0;
    check(stamped, "set distinguishable input timestamps");
    if (!stamped) goto cleanup;
    input = open(path, O_RDONLY);
    check(input >= 0, "reopen input with no previous I/O accounting");
    if (input < 0) goto cleanup;
    int pipe_ok = pipe2(pipefd, O_NONBLOCK) == 0;
    check(pipe_ok, "prepare writable pipe for EOF transfer");
    if (!pipe_ok) goto cleanup;

    long transferred = syscall(SYS_sendfile, pipefd[1], input, NULL, PAGE_BYTES);
    check(transferred == 0, "report EOF without transferring bytes");
    check(lseek(input, 0, SEEK_CUR) == 0, "EOF leaves the input position unchanged");
    close(input);
    input = -1;
    struct stat metadata;
    int stated = stat(path, &metadata) == 0;
    check(stated, "observe input metadata after closing the reader");
    if (stated) {
        printf("METADATA_RESULT: sendfile=%ld atime=%lld mtime=%lld\n",
               transferred, (long long)metadata.st_atim.tv_sec,
               (long long)metadata.st_mtim.tv_sec);
        check(metadata.st_atim.tv_sec != times[0].tv_sec,
              "EOF read retains access-time bookkeeping");
        check(metadata.st_mtim.tv_sec == times[1].tv_sec,
              "EOF read preserves the modification time");
    }

cleanup:
    if (input >= 0) close(input);
    if (pipefd[0] >= 0) close(pipefd[0]);
    if (pipefd[1] >= 0) close(pipefd[1]);
    unlink(path);
}

int main(void)
{
    transfer_with_backpressure(0, 0);
    transfer_with_backpressure(0, 1);
    transfer_with_backpressure(1, 0);
    transfer_with_backpressure(1, 1);
    eof_read_metadata();
    puts(failures == 0 ? "TEST PASSED" : "TEST FAILED");
    return failures != 0;
}
