// bugfix-eventfd-short-copy: the fixed 8-byte eventfd record is copied
// all-or-error; a copy that straddles into a PROT_NONE page reports EFAULT,
// never a 4-byte short read, and the claimed counter is consumed (取出即
// 消费, the same dequeue-before-copy contract as signalfd/inotify).
//
// Linux fs/eventfd.c (eventfd_read) copies the counter with a full-record
// store; a torn copy fails the whole record with -EFAULT while the counter
// decrement stands, so the follow-up read observes EAGAIN.  Only a complete
// 8-byte copy reports 8.
#define _GNU_SOURCE

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/uio.h>
#include <unistd.h>

static int fail(const char *what, long got, int err)
{
    fprintf(stderr, "%s: got %ld (errno=%d)\n", what, got, err);
    return EXIT_FAILURE;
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

    int efd = eventfd(7, EFD_NONBLOCK);
    if (efd < 0)
        return fail("eventfd", -1, errno);

    // 1. A scalar copy whose last four bytes land on the PROT_NONE page is
    // a torn RECORD: -1/EFAULT, never a short read of 4.
    char *end = area + page - 4;
    errno = 0;
    ssize_t ret = read(efd, end, 8);
    int ret_err = errno;
    if (ret != -1 || ret_err != EFAULT)
        return fail("cross-page read must report -1/EFAULT", ret, ret_err);

    // The claimed counter is consumed even by the torn copy: nothing is
    // pending and nothing replays.
    errno = 0;
    ssize_t again = read(efd, end, 8);
    int again_err = errno;
    if (again != -1 || again_err != EAGAIN)
        return fail("torn record must consume the counter", again, again_err);

    // 2. Control: a full 8-byte copy returns 8 with the written value.
    uint64_t value = 42;
    if (write(efd, &value, sizeof value) != (ssize_t)sizeof value)
        return fail("eventfd write", -1, errno);
    char buf[8];
    errno = 0;
    ssize_t full = read(efd, buf, sizeof buf);
    uint64_t observed = 0;
    memcpy(&observed, buf, sizeof observed);
    if (full != 8 || observed != 42)
        return fail("full read must return 8 and the value", full,
                    (int)observed);

    // 3. The vectored entry point (readv) is all-or-error on the same
    // record: an iovec straddling into the PROT_NONE page reports EFAULT.
    if (write(efd, &value, sizeof value) != (ssize_t)sizeof value)
        return fail("eventfd write", -1, errno);
    struct iovec iov[2];
    iov[0].iov_base = area + page - 4;
    iov[0].iov_len = 4;
    iov[1].iov_base = area + page;
    iov[1].iov_len = 4;
    errno = 0;
    ssize_t torn = readv(efd, iov, 2);
    int torn_err = errno;
    if (torn != -1 || torn_err != EFAULT)
        return fail("cross-page readv must report -1/EFAULT", torn, torn_err);
    errno = 0;
    again = read(efd, buf, sizeof buf);
    if (again != -1 || errno != EAGAIN)
        return fail("readv torn record must consume the counter", again, errno);

    // 4. readv control: a clean vectored copy returns 8.
    if (write(efd, &value, sizeof value) != (ssize_t)sizeof value)
        return fail("eventfd write", -1, errno);
    struct iovec clean_iov;
    clean_iov.iov_base = buf;
    clean_iov.iov_len = sizeof buf;
    errno = 0;
    ssize_t full_v = readv(efd, &clean_iov, 1);
    if (full_v != 8)
        return fail("clean readv must return 8", full_v, errno);

    close(efd);
    puts("bugfix-eventfd-short-copy: PASS");
    return EXIT_SUCCESS;
}
