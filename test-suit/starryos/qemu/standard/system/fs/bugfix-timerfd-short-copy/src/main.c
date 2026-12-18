// bugfix-timerfd-short-copy: read(timerfd) whose 8-byte count copy straddles
// into an unmapped page must report the already-copied prefix as a short read.
//
// Linux fs/timerfd.c returns copy_to_iter's non-zero count as the read result
// and turns only a zero-byte copy into EFAULT.  The expiration count is
// claimed before copyout, so a follow-up non-blocking read observes EAGAIN.
#define _GNU_SOURCE

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/timerfd.h>
#include <sys/uio.h>
#include <time.h>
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

    int tfd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    if (tfd < 0)
        return fail("timerfd_create", -1, errno);

    struct itimerspec its;
    memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = 20 * 1000 * 1000; // 20 ms one-shot
    if (timerfd_settime(tfd, 0, &its, NULL) != 0)
        return fail("timerfd_settime", -1, errno);
    usleep(60 * 1000); // let the timer expire

    // An 8-byte count whose last 4 bytes land on the PROT_NONE page: the copy
    // stops at the boundary and the read must return that prefix of 4.
    char *end = area + page - 4;
    errno = 0;
    ssize_t ret = read(tfd, end, 8);
    int ret_err = errno;
    if (ret != 4 || ret_err != 0)
        return fail("cross-page read must return the copied prefix of 4", ret,
                    ret_err);

    // The claimed count is consumed even by the short copy: the following
    // non-blocking read finds nothing pending.
    errno = 0;
    ssize_t again = read(tfd, end, 8);
    int again_err = errno;
    if (again != -1 || again_err != EAGAIN)
        return fail("follow-up read must observe EAGAIN", again, again_err);

    // Control: a full 8-byte copy still returns 8.
    its.it_value.tv_nsec = 20 * 1000 * 1000;
    if (timerfd_settime(tfd, 0, &its, NULL) != 0)
        return fail("timerfd_settime (control)", -1, errno);
    usleep(60 * 1000);
    char buf[8];
    errno = 0;
    ssize_t full = read(tfd, buf, sizeof buf);
    if (full != 8)
        return fail("control read must return 8", full, errno);

    // A request shorter than the 8-byte expiration count is EINVAL and must
    // not consume the pending count (Linux fs/timerfd.c checks
    // iov_iter_count(to) < sizeof(ticks) before taking it).
    its.it_value.tv_nsec = 20 * 1000 * 1000;
    if (timerfd_settime(tfd, 0, &its, NULL) != 0)
        return fail("timerfd_settime (short request)", -1, errno);
    usleep(60 * 1000);
    char small[4];
    errno = 0;
    ssize_t rejected = read(tfd, small, sizeof small);
    int rejected_err = errno;
    if (rejected != -1 || rejected_err != EINVAL)
        return fail("4-byte read must be rejected with EINVAL", rejected,
                    rejected_err);

    // The rejected read must not have consumed the expiration: a full read
    // still observes the count.
    errno = 0;
    uint64_t kept = 0;
    ssize_t after = read(tfd, &kept, sizeof kept);
    if (after != 8 || kept != 1)
        return fail("expiration must survive the rejected read", after,
                    (int)kept);

    // The vectored entry point (readv) follows the same rule: an iovec
    // straddling into the PROT_NONE page copies the prefix and returns it
    // as a short read (Linux timerfd_read uses one copy path for both
    // entries).
    its.it_value.tv_nsec = 20 * 1000 * 1000;
    if (timerfd_settime(tfd, 0, &its, NULL) != 0)
        return fail("timerfd_settime (readv)", -1, errno);
    usleep(60 * 1000);
    struct iovec iov[2];
    iov[0].iov_base = area + page - 4;
    iov[0].iov_len = 4;
    iov[1].iov_base = area + page;
    iov[1].iov_len = 4;
    errno = 0;
    ssize_t torn = readv(tfd, iov, 2);
    int torn_err = errno;
    if (torn != 4 || torn_err != 0)
        return fail("cross-page readv must return the copied prefix of 4", torn,
                    torn_err);
    errno = 0;
    uint64_t kept2 = 0;
    struct iovec clean_iov;
    clean_iov.iov_base = &kept2;
    clean_iov.iov_len = sizeof kept2;
    ssize_t after2 = readv(tfd, &clean_iov, 1);
    if (after2 != -1 || errno != EAGAIN)
        return fail("readv short copy consumes the count", after2, errno);

    // readv control: a full copy still returns 8.
    its.it_value.tv_nsec = 20 * 1000 * 1000;
    if (timerfd_settime(tfd, 0, &its, NULL) != 0)
        return fail("timerfd_settime (readv control)", -1, errno);
    usleep(60 * 1000);
    uint64_t ticks = 0;
    clean_iov.iov_base = &ticks;
    clean_iov.iov_len = sizeof ticks;
    ssize_t full_v = readv(tfd, &clean_iov, 1);
    if (full_v != 8)
        return fail("control readv must return 8", full_v, errno);

    close(tfd);
    puts("timerfd read returns the copied prefix on a cross-page copy and "
         "rejects short requests");
    return EXIT_SUCCESS;
}
