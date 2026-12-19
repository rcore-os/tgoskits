// bugfix-pipe-short-copy: pipe reads follow Linux fs/pipe.c pipe_read
// fault semantics, with the pipe_buffer (PipeBuffer, PIPE_BUF-granular,
// write-side merge) as the copy unit.  When a user-copy fault tears a
// segment:
//   - with nothing delivered yet the read reports -1/EFAULT and consumes
//     nothing (every byte stays in the stream),
//   - with an already-delivered segment the read returns that prefix as
//     a short read and consumes exactly it.
//
// Linux fs/pipe.c:435-443: when copy_page_to_iter comes up short and no
// prefix was accumulated, the read reports -EFAULT without advancing
// buf->offset/buf->len; with an accumulated prefix it breaks and returns
// the prefix count.  Adjacent small writes merge into one pipe_buffer
// (PIPE_BUF_FLAG_CAN_MERGE), so a torn copy covers the whole merged
// segment.  The generic short-write destination used to turn a torn copy
// into a successful short read that consumed the torn prefix, a Linux
// ABI regression.
#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/uio.h>
#include <unistd.h>

static int fail(const char *what, long got, int err)
{
    fprintf(stderr, "%s: got %ld (errno=%d)\n", what, got, err);
    return EXIT_FAILURE;
}

static void fill_pattern(char *buf, size_t len, char seed)
{
    for (size_t i = 0; i < len; i++)
        buf[i] = (char)(seed + (i % 26));
}

int main(void)
{
    long page = sysconf(_SC_PAGESIZE);
    char *area = mmap(NULL, (size_t)page * 3, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (area == MAP_FAILED)
        return fail("mmap", -1, errno);
    if (mprotect(area + 2 * page, (size_t)page, PROT_NONE) != 0)
        return fail("mprotect", -1, errno);

    size_t good_len = 70000;
    char *good = malloc(good_len);
    if (!good)
        return fail("malloc", -1, errno);

    int pfd[2];
    if (pipe(pfd) != 0)
        return fail("pipe", -1, errno);

    // ---- 1. Torn merged segment: -1/EFAULT, stream untouched ----------
    // A 1-byte write followed by a 200-byte write merges into ONE
    // PipeBuffer (write-side merge_from, PIPE_BUF granularity — the same
    // contract as Linux's PIPE_BUF_FLAG_CAN_MERGE pages).  Linux's
    // pipe_read copies a pipe_buffer with one copy_page_to_iter call: a
    // torn copy with no delivered prefix reports -EFAULT and leaves
    // buf->offset/buf->len untouched, so all 201 bytes must survive.
    char sentinel = 'S';
    if (write(pfd[1], &sentinel, 1) != 1)
        return fail("write sentinel", -1, errno);
    fill_pattern(good, 200, 'B');
    if (write(pfd[1], good, 200) != 200)
        return fail("write payload", -1, errno);

    int avail = 0;
    if (ioctl(pfd[0], FIONREAD, &avail) != 0 || avail != 201)
        return fail("avail after merge", avail, errno);

    char *split = area + 2 * page - 5;
    errno = 0;
    ssize_t ret = read(pfd[0], split, 201);
    int ret_err = errno;
    if (ret != -1 || ret_err != EFAULT)
        return fail("torn merged segment must report -1/EFAULT", ret, ret_err);

    // The merged segment survived untouched: read back all 201 bytes.
    ret = read(pfd[0], good + 200, 201);
    if (ret != 201)
        return fail("merged segment consumed by torn read", ret, errno);
    if (good[200] != 'S')
        return fail("sentinel byte changed", good[200], 0);
    fill_pattern(good + 500, 200, 'B');
    if (memcmp(good + 201, good + 500, 200) != 0)
        return fail("payload bytes changed", -1, 0);

    // ---- 1b. Torn segment after a delivered segment (short read) ------
    // A 5000-byte write splits into two PipeBuffers (4096 + 904).  A read
    // whose destination has 4100 writable bytes delivers the first
    // segment fully, tears 4 bytes into the second, and must return the
    // delivered 4096 as a short read while the second segment stays.
    size_t big = 5000;
    fill_pattern(good, big, 'D');
    if (write(pfd[1], good, (int)big) != (int)big)
        return fail("write two segments", -1, errno);

    char *split2 = area + 2 * page - 4100;
    errno = 0;
    ret = read(pfd[0], split2, big);
    ret_err = errno;
    if (ret != 4096)
        return fail("torn second pipe_buffer must short-read 4096",
                    ret, ret_err);

    // The second segment survived untouched: read back all 904 bytes.
    ret = read(pfd[0], good + big, 904);
    if (ret != 904)
        return fail("second pipe_buffer consumed by torn read", ret, errno);
    if (memcmp(good + big, good + 4096, 904) != 0)
        return fail("second pipe_buffer bytes changed", -1, 0);

    // ---- 2. Torn scalar read: -1/EFAULT, stream untouched -------------
    fill_pattern(good, 16, 'A');
    if (write(pfd[1], good, 16) != 16)
        return fail("write 16", -1, errno);

    char *end = area + 2 * page - 4;
    errno = 0;
    ret = read(pfd[0], end, 16);
    ret_err = errno;
    if (ret != -1 || ret_err != EFAULT)
        return fail("torn read must report -1/EFAULT", ret, ret_err);

    // Nothing was consumed: the full record is still readable.
    ret = read(pfd[0], good + 16, 16);
    if (ret != 16)
        return fail("torn read must not consume", ret, errno);
    for (int i = 0; i < 16; i++) {
        if (good[16 + i] != good[i])
            return fail("stream bytes changed after torn read", i, 0);
    }

    // ---- 3. Torn readv: -1/EFAULT, stream untouched -------------------
    fill_pattern(good, 16, 'a');
    if (write(pfd[1], good, 16) != 16)
        return fail("write 16 readv", -1, errno);

    struct iovec iov = { .iov_base = end, .iov_len = 16 };
    errno = 0;
    ret = readv(pfd[0], &iov, 1);
    ret_err = errno;
    if (ret != -1 || ret_err != EFAULT)
        return fail("torn readv must report -1/EFAULT", ret, ret_err);

    ret = read(pfd[0], good + 16, 16);
    if (ret != 16)
        return fail("torn readv must not consume", ret, errno);

    // ---- 4. Control: a clean read still delivers normally -------------
    fill_pattern(good, 100, 'C');
    if (write(pfd[1], good, 100) != 100)
        return fail("write control", -1, errno);
    ret = read(pfd[0], good + 200, 100);
    if (ret != 100 || memcmp(good, good + 200, 100) != 0)
        return fail("clean round-trip", ret, errno);

    printf("bugfix-pipe-short-copy: all checks passed\n");
    return EXIT_SUCCESS;
}
