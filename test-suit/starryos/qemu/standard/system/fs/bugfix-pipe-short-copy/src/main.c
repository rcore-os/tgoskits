// bugfix-pipe-short-copy: pipe reads follow Linux fs/pipe.c pipe_read
// fault semantics.  When a user-copy fault tears a segment:
//   - with nothing delivered yet the read reports -1/EFAULT and consumes
//     nothing (every byte stays in the stream),
//   - with an already-delivered prefix the read returns that prefix as a
//     short read and consumes exactly it.
//
// Linux fs/pipe.c:435-443: when copy_page_to_iter comes up short and no
// prefix was accumulated, the read reports -EFAULT without advancing
// buf->offset/buf->len; with an accumulated prefix it breaks and returns
// the prefix count.  The generic short-write destination used to turn a
// torn copy into a successful short read that consumed the torn prefix,
// a Linux ABI regression.
//
// Case 3 runs first so the ring-buffer indices start at zero: the wrap
// layout depends on the absolute read/write indices (ringbuf judges the
// wrap by the index quotient parity over 2*capacity), so a known start
// pins the delivered prefix to exactly one byte.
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
    char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (area == MAP_FAILED)
        return fail("mmap", -1, errno);
    if (mprotect(area + page, (size_t)page, PROT_NONE) != 0)
        return fail("mprotect", -1, errno);

    size_t good_len = 70000;
    char *good = malloc(good_len);
    if (!good)
        return fail("malloc", -1, errno);

    int pfd[2];
    if (pipe(pfd) != 0)
        return fail("pipe", -1, errno);

    // ---- 1. Torn segment after a delivered prefix (runs first) --------
    // Pin the ring's read index against the buffer tail so the delivered
    // prefix is exactly one byte: fill 65535 of the 65536-byte ring, drain
    // all 65535, then write a 1-byte sentinel followed by 200 payload
    // bytes.  as_slices() is then (1, 200): reading 201 into a destination
    // whose first 5 bytes are writable delivers the sentinel, tears 4
    // bytes into the payload, and must return the delivered 1 as a short
    // read while the payload stays in the stream.
    size_t ring_fill = 65535;
    if (ring_fill > good_len)
        return fail("pattern buffer too small", (long)good_len, 0);
    fill_pattern(good, ring_fill, 'A');
    size_t off = 0;
    while (off < ring_fill) {
        ssize_t w = write(pfd[1], good + off, ring_fill - off);
        if (w <= 0)
            return fail("fill ring", w, errno);
        off += (size_t)w;
    }
    off = 0;
    while (off < ring_fill) {
        ssize_t r = read(pfd[0], good + off, ring_fill - off);
        if (r <= 0)
            return fail("drain ring", r, errno);
        off += (size_t)r;
    }
    char sentinel = 'S';
    if (write(pfd[1], &sentinel, 1) != 1)
        return fail("write sentinel", -1, errno);
    fill_pattern(good, 200, 'B');
    if (write(pfd[1], good, 200) != 200)
        return fail("write wrap", -1, errno);

    int avail = 0;
    if (ioctl(pfd[0], FIONREAD, &avail) != 0 || avail != 201)
        return fail("avail after wrap", avail, errno);

    char *split = area + page - 5;
    errno = 0;
    ssize_t ret = read(pfd[0], split, 201);
    int ret_err = errno;
    if (ret != 1)
        return fail("torn second segment must return the delivered 1",
                    ret, ret_err);

    // The payload slice survived untouched: read back all 200 bytes.
    ret = read(pfd[0], good + 200, 200);
    if (ret != 200)
        return fail("payload consumed by torn read", ret, errno);
    fill_pattern(good + 400, 200, 'B');
    if (memcmp(good + 200, good + 400, 200) != 0)
        return fail("payload bytes changed", -1, 0);

    // ---- 2. Torn scalar read: -1/EFAULT, stream untouched -------------
    fill_pattern(good, 16, 'A');
    if (write(pfd[1], good, 16) != 16)
        return fail("write 16", -1, errno);

    char *end = area + page - 4;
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
