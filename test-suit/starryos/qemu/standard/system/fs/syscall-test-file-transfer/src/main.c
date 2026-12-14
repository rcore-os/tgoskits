#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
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

enum metadata_case { READ_EOF, WRITE_SEALED, INVALID_OUTPUT, ZERO_LENGTH };

static void transfer_read_metadata(enum metadata_case scenario, int explicit_offset)
{
    char path[] = "/tmp/file-transfer-metadata-XXXXXX";
    int input = mkstemp(path);
    int output = -1;
    int pipefd[2] = {-1, -1};
    check(input >= 0, "create metadata input file");
    if (input < 0) return;
    if (scenario != READ_EOF) {
        char block[PAGE_BYTES];
        memset(block, 'A', sizeof(block));
        ssize_t written = write(input, block, sizeof(block));
        check(written == PAGE_BYTES, "prepare input for rejected or empty transfer");
        if (written != PAGE_BYTES) goto cleanup;
    }
    close(input);
    input = -1;

    struct timespec times[2] = {{1000000000, 0}, {1000000000, 0}};
    int stamped = syscall(SYS_utimensat, AT_FDCWD, path, times, 0) == 0;
    check(stamped, "set distinguishable input timestamps");
    if (!stamped) goto cleanup;
    input = open(path, O_RDONLY);
    check(input >= 0, "reopen input with no previous I/O accounting");
    if (input < 0) goto cleanup;
    if (scenario == WRITE_SEALED) {
        output = syscall(SYS_memfd_create, "file-transfer-sealed", MFD_ALLOW_SEALING);
        check(output >= 0, "create sealable output memfd");
        if (output < 0) goto cleanup;
        int sealed = fcntl(output, F_ADD_SEALS, F_SEAL_WRITE) == 0;
        check(sealed, "reject output writes with F_SEAL_WRITE");
        if (!sealed) goto cleanup;
    } else if (scenario != INVALID_OUTPUT) {
        int pipe_ok = pipe2(pipefd, O_NONBLOCK) == 0;
        check(pipe_ok, "prepare writable pipe for metadata transfer");
        if (!pipe_ok) goto cleanup;
    }

    errno = 0;
    off_t offset = 0;
    long transferred = syscall(SYS_sendfile, output >= 0 ? output : pipefd[1],
                               input, explicit_offset ? &offset : NULL,
                               scenario == ZERO_LENGTH ? 0 : PAGE_BYTES);
    int transfer_errno = errno;
    if (scenario == WRITE_SEALED)
        check(transferred == -1 && transfer_errno == EPERM, "reject a sealed output write");
    else if (scenario == INVALID_OUTPUT)
        check(transferred == -1 && transfer_errno == EBADF, "reject an invalid output fd");
    else
        check(transferred == 0, "report an empty transfer");
    check(lseek(input, 0, SEEK_CUR) == 0, "zero-byte transfers preserve the input position");
    close(input);
    input = -1;
    struct stat metadata;
    int stated = stat(path, &metadata) == 0;
    check(stated, "observe input metadata after closing the reader");
    if (stated) {
        printf("METADATA_RESULT: scenario=%d sendfile=%ld errno=%d atime=%lld mtime=%lld\n",
               scenario, transferred, transfer_errno, (long long)metadata.st_atim.tv_sec,
               (long long)metadata.st_mtim.tv_sec);
        int read_attempted = scenario == READ_EOF || scenario == WRITE_SEALED;
        check((metadata.st_atim.tv_sec != times[0].tv_sec) == read_attempted,
              "account for source reads independently of output success");
        check(metadata.st_mtim.tv_sec == times[1].tv_sec,
              "read-side transfers preserve the modification time");
    }

cleanup:
    if (input >= 0) close(input);
    if (output >= 0) close(output);
    if (pipefd[0] >= 0) close(pipefd[0]);
    if (pipefd[1] >= 0) close(pipefd[1]);
    unlink(path);
}

/* Sharing an inode does not imply sharing an open file description. */
static void transfer_between_files(void)
{
    char path[] = "/tmp/file-transfer-owners-XXXXXX";
    int input = mkstemp(path);
    int alias = dup(input);
    int other = open(path, O_RDWR);
    char data[12];
    unlink(path);
    int ready = input >= 0 && alias >= 0 && other >= 0
        && write(input, "abcdefgh", 8) == 8 && lseek(input, 2, SEEK_SET) == 2;
    check(ready, "prepare shared and independent cursors on the same inode");
    if (!ready) goto cleanup;

    check(syscall(SYS_sendfile, alias, input, NULL, 4) == 4
              && lseek(input, 0, SEEK_CUR) == 6 && lseek(alias, 0, SEEK_CUR) == 6
              && pread(other, data, sizeof(data), 0) == 8 && !memcmp(data, "abcdefgh", 8),
          "a shared input and output cursor advances only once");
    off_t offset = 0;
    check(syscall(SYS_sendfile, input, alias, &offset, 2) == 2 && offset == 2
              && lseek(alias, 0, SEEK_CUR) == 8
              && pread(other, data, 8, 0) == 8 && !memcmp(data, "abcdefab", 8),
          "an explicit source offset leaves the shared cursor to the writer");

    check(syscall(SYS_sendfile, input, other, NULL, 4) == 4
              && lseek(input, 0, SEEK_CUR) == 12 && lseek(other, 0, SEEK_CUR) == 4
              && pread(input, data, 12, 0) == 12 && !memcmp(data, "abcdefababcd", 12),
          "independent opens advance both cursors even on the same inode");
    check(lseek(input, 8, SEEK_SET) == 8 && syscall(SYS_sendfile, other, input, NULL, 6) == 4
              && lseek(alias, 0, SEEK_CUR) == 12 && lseek(other, 0, SEEK_CUR) == 8
              && pread(other, data, 12, 0) == 12 && !memcmp(data, "abcdabcdabcd", 12),
          "reverse transfer stops at EOF and preserves both positions");

    /* The other users of the common transfer loop keep their own offset rules. */
    off_t from = 2, to = 8;
    check(syscall(SYS_copy_file_range, input, &from, other, &to, 2, 0) == 2
              && from == 4 && to == 10 && lseek(input, 0, SEEK_CUR) == 12
              && lseek(other, 0, SEEK_CUR) == 8 && pread(input, data, 2, 8) == 2
              && !memcmp(data, "cd", 2),
          "copy_file_range writes back both explicit offsets");
    int p[2];
    int opened = pipe(p) == 0;
    check(opened, "prepare a splice pipe");
    if (opened) {
        check(syscall(SYS_splice, other, NULL, p[1], NULL, 2, 0) == 2
                  && read(p[0], data, 2) == 2 && !memcmp(data, "cd", 2)
                  && lseek(other, 0, SEEK_CUR) == 10,
              "splice advances a direct source and preserves its bytes");
        check(syscall(SYS_splice, p[0], NULL, input, NULL, 2, SPLICE_F_NONBLOCK) == -1
                  && errno == EAGAIN && lseek(input, 0, SEEK_CUR) == 12,
              "nonblocking splice on an empty pipe preserves the output cursor");
        close(p[0]);
        close(p[1]);
    }

cleanup:
    if (other >= 0) close(other);
    if (alias >= 0) close(alias);
    if (input >= 0) close(input);
}

/* A grow seal rejects the first write unit extending beyond EOF. */
static void transfer_to_bounded_file(int explicit_offset, size_t limit)
{
    int in = syscall(SYS_memfd_create, "transfer-source", 0);
    int out = syscall(SYS_memfd_create, "transfer-destination", MFD_ALLOW_SEALING);
    char data[2 * PAGE_BYTES], received[PAGE_BYTES];
    memset(data, 'A', PAGE_BYTES);
    memset(data + PAGE_BYTES, 'B', PAGE_BYTES);
    off_t offset = 0;
    off_t initial = explicit_offset ? 17 : 0;
    int ready = in >= 0 && out >= 0 && write(in, data, sizeof(data)) == sizeof(data)
        && lseek(in, initial, SEEK_SET) == initial && ftruncate(out, limit) == 0
        && fcntl(out, F_ADD_SEALS, F_SEAL_GROW) == 0;
    check(ready, "prepare a grow-sealed destination");
    if (!ready) goto cleanup;

    long n = syscall(SYS_sendfile, out, in, explicit_offset ? &offset : NULL, sizeof(data));
    int error = errno;
    off_t pos = lseek(in, 0, SEEK_CUR);
    off_t end = lseek(out, 0, SEEK_CUR);
    printf("BOUNDED_RESULT: explicit=%d limit=%zu ret=%ld input=%lld offset=%lld output=%lld\n",
           explicit_offset, limit, n, (long long)pos, (long long)offset, (long long)end);
    if (limit < PAGE_BYTES) {
        check(n == -1 && error == EPERM && pos == initial && end == 0 && offset == 0
                  && pread(out, received, limit, 0) == (ssize_t)limit
                  && !memcmp(received, (char[PAGE_BYTES]){0}, limit),
              "grow seal rejects a first page crossing EOF without modifying the file");
        struct iovec vec = { .iov_base = data, .iov_len = limit + 1 };
        check(write(out, data, limit + 1) == -1 && errno == EPERM
                  && writev(out, &vec, 1) == -1 && errno == EPERM
                  && syscall(SYS_pwritev2, out, &vec, 1, -1L, -1L, 0) == -1 && errno == EPERM
                  && lseek(out, 0, SEEK_CUR) == 0,
              "sequential writes share the same grow-seal boundary");
        check(syscall(SYS_sendfile, out, in, explicit_offset ? &offset : NULL, limit) == (long)limit
                  && pread(out, received, limit, 0) == (ssize_t)limit && !memcmp(data, received, limit),
              "retry confined to the existing file succeeds");
        goto cleanup;
    }
    check(n == PAGE_BYTES && end == n && pos == (explicit_offset ? initial : n)
              && (!explicit_offset || offset == n)
              && pread(out, received, sizeof(received), 0) == n && !memcmp(data, received, PAGE_BYTES),
          "a subsequent rejection retains only the accepted prefix");
    errno = 0;
    check(syscall(SYS_sendfile, out, in, explicit_offset ? &offset : NULL, 1) == -1
              && errno == EPERM && lseek(out, 0, SEEK_CUR) == end && lseek(in, 0, SEEK_CUR) == pos
              && (!explicit_offset || offset == (off_t)limit),
          "retry at the grow seal rejects the write without moving either cursor");

cleanup:
    if (out >= 0) close(out);
    if (in >= 0) close(in);
}

/* Each child runs a single I/O operation. Observe a blocking point or
 * collect its exit status before allowing the next operation to proceed. */
static int wait_for_block_or_exit(pid_t child, int *status)
{
    char path[64], state[512];
    snprintf(path, sizeof(path), "/proc/%d/status", (int)child);
    for (;;) {
        pid_t done = waitpid(child, status, WNOHANG);
        if (done == child) return 1;
        if (done < 0) return -1;
        int fd = open(path, O_RDONLY);
        if (fd < 0) {
            if (errno != ENOENT && errno != ESRCH) return -1;
            /* The task may have exited between waitpid and open. */
            sched_yield();
            continue;
        }
        ssize_t n = read(fd, state, sizeof(state) - 1);
        close(fd);
        if (n > 0) {
            state[n] = 0;
            if (strstr(state, "State:\tS")) return 0;
        }
        sched_yield();
    }
}

static void transfer_with_shared_reader(void)
{
    int input = syscall(SYS_memfd_create, "shared-reader", 0);
    int p[2] = {-1, -1};
    char data[3 * PAGE_BYTES], received[2 * PAGE_BYTES];
    for (int i = 0; i < 3; ++i)
        memset(data + i * PAGE_BYTES, 'A' + i, PAGE_BYTES);
    int ready = input >= 0 && write(input, data, sizeof(data)) == sizeof(data)
        && lseek(input, 0, SEEK_SET) == 0 && pipe(p) == 0
        && fcntl(p[1], F_SETPIPE_SZ, PAGE_BYTES) == PAGE_BYTES;
    check(ready, "prepare a shared reader and a one-page pipe");
    if (!ready) goto cleanup;

    pid_t sender = fork();
    if (sender == 0) {
        long n = syscall(SYS_sendfile, p[1], input, NULL, sizeof(received));
        _exit(n == PAGE_BYTES ? 1 : n == 2 * PAGE_BYTES ? 2 : 0);
    }
    check(sender > 0, "start the file transfer");
    if (sender < 0) goto cleanup;
    close(p[1]);
    p[1] = -1;

    /* POLLIN proves page A was written. Linux may already have returned a
     * short count. A second chunk cannot finish before we drain the pipe. */
    struct pollfd readable = { .fd = p[0], .events = POLLIN };
    int started = poll(&readable, 1, -1) == 1 && (readable.revents & POLLIN);
    int rs = 0, ss = 0;
    int sent = started ? wait_for_block_or_exit(sender, &ss) : -1;
    pid_t reader = sent >= 0 ? fork() : -1;
    if (reader == 0) {
        unsigned char byte;
        _exit(read(input, &byte, 1) == 1 ? byte : 0);
    }
    int done = reader > 0 ? wait_for_block_or_exit(reader, &rs) : -1;
    size_t used = 0;
    while (used < sizeof(received)) {
        ssize_t n = read(p[0], received + used, sizeof(received) - used);
        if (n <= 0) break;
        used += n;
    }
    int waited = sent == 1 || waitpid(sender, &ss, 0) == sender;
    if (reader > 0 && done != 1) waited &= waitpid(reader, &rs, 0) == reader;
    off_t pos = lseek(input, 0, SEEK_CUR);
    int byte = WIFEXITED(rs) ? WEXITSTATUS(rs) : 0;
    printf("SHARED_RESULT: sent=%zu reader=%d position=%lld\n", used, byte, (long long)pos);
    check(done >= 0 && waited && WIFEXITED(ss) && WEXITSTATUS(ss) * PAGE_BYTES == (int)used
              && (used == PAGE_BYTES || used == 2 * PAGE_BYTES) && pos == (off_t)used + 1,
          "a concurrent read and the transfer both contribute to the shared cursor");
    /* The read may serialize between chunks or after the entire transfer. */
    check(used >= PAGE_BYTES && !memcmp(received, data, PAGE_BYTES)
              && ((byte == 'B' && !memcmp(received + PAGE_BYTES, data + PAGE_BYTES + 1,
                                          used - PAGE_BYTES))
                  || (byte == 'C' && used == 2 * PAGE_BYTES && !memcmp(received, data, used))),
          "shared readers consume disjoint bytes in cursor order");

cleanup:
    if (input >= 0) close(input);
    if (p[0] >= 0) close(p[0]);
    if (p[1] >= 0) close(p[1]);
}

int main(void)
{
    transfer_with_backpressure(0, 0);
    transfer_with_backpressure(0, 1);
    transfer_with_backpressure(1, 0);
    transfer_with_backpressure(1, 1);
    transfer_between_files();
    transfer_with_shared_reader();
    transfer_to_bounded_file(0, 37);
    transfer_to_bounded_file(0, PAGE_BYTES);
    transfer_to_bounded_file(1, PAGE_BYTES);
    transfer_read_metadata(READ_EOF, 0);
    transfer_read_metadata(WRITE_SEALED, 0);
    transfer_read_metadata(WRITE_SEALED, 1);
    transfer_read_metadata(INVALID_OUTPUT, 0);
    transfer_read_metadata(ZERO_LENGTH, 0);
    puts(failures == 0 ? "TEST PASSED" : "TEST FAILED");
    return failures != 0;
}
