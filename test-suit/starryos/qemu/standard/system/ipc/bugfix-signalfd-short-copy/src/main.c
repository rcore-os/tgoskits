// bugfix-signalfd-short-copy: a signalfd read whose later record straddles
// into a PROT_NONE page must return the completed prefix instead of folding
// the whole read into EFAULT.
//
// Linux fs/signalfd.c: the signal is dequeued before the copy (:216-219, so a
// torn record's signal is consumed), each record copies record-atomically
// (:148-149 copy_to_iter_full), and the read returns `total ? total : ret`
// (:226): the prefix wins once a whole record was copied; only a
// zero-progress failure reports -EFAULT.
#define _GNU_SOURCE

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/signalfd.h>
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

    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    sigaddset(&mask, SIGUSR2);
    if (sigprocmask(SIG_BLOCK, &mask, NULL) != 0)
        return fail("sigprocmask", -1, errno);
    int sfd = signalfd(-1, &mask, SFD_NONBLOCK);
    if (sfd < 0)
        return fail("signalfd", -1, errno);

    // Queue two signals (blocked, so they stay pending).
    if (raise(SIGUSR1) != 0 || raise(SIGUSR2) != 0)
        return fail("raise", -1, errno);

    // The first 128-byte record fits fully; the second tears after four
    // writable bytes.  The read must report the one complete record (128),
    // not EFAULT.
    char *end = area + page - 128 - 4;
    errno = 0;
    ssize_t ret = read(sfd, end, 256);
    int ret_err = errno;
    if (ret != 128 || ret_err != 0)
        return fail("two-record read must return the copied prefix of 128", ret,
                    ret_err);

    // Both signals are consumed (dequeued before the copy): nothing pending,
    // the torn one is not replayed either.
    errno = 0;
    ssize_t again = read(sfd, end, 256);
    int again_err = errno;
    if (again != -1 || again_err != EAGAIN)
        return fail("torn record must not replay", again, again_err);

    // A tear on the FIRST record has no prefix to report: -1/EFAULT.
    if (raise(SIGUSR2) != 0)
        return fail("raise", -1, errno);
    char *tear = area + page - 4;
    errno = 0;
    ssize_t zero = read(sfd, tear, 128);
    int zero_err = errno;
    if (zero != -1 || zero_err != EFAULT)
        return fail("zero-progress tear must report -1/EFAULT", zero, zero_err);

    // The vectored entry point (readv) follows the same rules: a complete
    // first record plus a torn second record returns the 128-byte prefix,
    // and a zero-progress tear reports -1/EFAULT (Linux signalfd_read uses
    // one copy path for both entries).
    if (raise(SIGUSR1) != 0 || raise(SIGUSR2) != 0)
        return fail("raise", -1, errno);
    struct iovec iov[2];
    iov[0].iov_base = area + page - 128 - 4;
    iov[0].iov_len = 128 + 4;
    iov[1].iov_base = area + page;
    iov[1].iov_len = 128;
    errno = 0;
    ssize_t torn = readv(sfd, iov, 2);
    int torn_err = errno;
    if (torn != 128 || torn_err != 0)
        return fail("two-record readv must return the copied prefix of 128",
                    torn, torn_err);
    errno = 0;
    ssize_t again_v = readv(sfd, iov, 2);
    if (again_v != -1 || errno != EAGAIN)
        return fail("readv torn record must not replay", again_v, errno);

    if (raise(SIGUSR2) != 0)
        return fail("raise", -1, errno);
    struct iovec tear_iov;
    tear_iov.iov_base = area + page - 4;
    tear_iov.iov_len = 128;
    errno = 0;
    ssize_t zero_v = readv(sfd, &tear_iov, 1);
    if (zero_v != -1 || errno != EFAULT)
        return fail("zero-progress readv tear must report -1/EFAULT", zero_v,
                    errno);

    puts("bugfix-signalfd-short-copy: PASS");
    return EXIT_SUCCESS;
}
