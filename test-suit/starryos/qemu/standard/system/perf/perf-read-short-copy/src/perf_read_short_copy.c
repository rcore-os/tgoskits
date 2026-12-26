/* perf-read-short-copy: reading a counting perf event copies a fixed u64
 * record; a copy straddling into a PROT_NONE page must report EFAULT
 * (all-or-error), never a 4-byte short read, and the event stays readable.
 *
 * Linux kernel/events/core.c (perf_read) uses copy_to_iter on the fixed
 * record and reports -EFAULT on a torn copy; a counting event recomputes
 * its value on every read, so nothing is lost and the follow-up read
 * succeeds. */
#define _GNU_SOURCE

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>

#ifndef SYS_perf_event_open
#define SYS_perf_event_open 241
#endif

/* The musl cross sysroot has no linux/perf_event.h; mirror the uapi layout
 * the sibling perf suites use. */
#define PERF_TYPE_SOFTWARE 1u
#define PERF_COUNT_SW_TASK_CLOCK 1u
#define PERF_ATTR_SIZE_VER9 144u
#define PERF_EVENT_IOC_ENABLE 0x2400u
#define PERF_EVENT_IOC_DISABLE 0x2401u

struct perf_event_attr_v9 {
    uint32_t type;
    uint32_t size;
    uint64_t config;
    uint64_t sample_period;
    uint64_t sample_type;
    uint64_t read_format;
    uint64_t flags;
    uint32_t wakeup_events;
    uint32_t bp_type;
    uint64_t config1;
    uint64_t config2;
    uint64_t branch_sample_type;
    uint64_t sample_regs_user;
    uint32_t sample_stack_user;
    int32_t clockid;
    uint64_t sample_regs_intr;
    uint32_t aux_watermark;
    uint16_t sample_max_stack;
    uint16_t reserved_2;
    uint32_t aux_sample_size;
    uint32_t aux_action;
    uint64_t sig_data;
    uint64_t config3;
    uint64_t config4;
};

_Static_assert(sizeof(struct perf_event_attr_v9) == PERF_ATTR_SIZE_VER9,
               "perf_event_attr v9 layout mismatch");

static int fail(const char *what, long got, int err)
{
    fprintf(stderr, "%s: got %ld (errno=%d)\n", what, got, err);
    return EXIT_FAILURE;
}

static long perf_open(void *attr, int pid, int cpu, int group_fd,
                      unsigned long flags)
{
    return syscall(SYS_perf_event_open, attr, pid, cpu, group_fd, flags);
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

    struct perf_event_attr_v9 attr;
    memset(&attr, 0, sizeof attr);
    attr.type = PERF_TYPE_SOFTWARE;
    attr.size = PERF_ATTR_SIZE_VER9;
    attr.config = PERF_COUNT_SW_TASK_CLOCK;
    attr.flags = 1; /* disabled */
    long pfd = perf_open(&attr, 0, -1, -1, 0);
    if (pfd < 0 && (errno == EACCES || errno == EPERM || errno == ENOENT)) {
        printf("SKIP: perf_event_open unavailable (errno=%d)\n", errno);
        printf("TEST PASSED\n");
        return 0;
    }
    if (pfd < 0)
        return fail("perf_event_open", pfd, errno);
    if (ioctl(pfd, PERF_EVENT_IOC_ENABLE, 0) != 0)
        return fail("PERF_EVENT_IOC_ENABLE", -1, errno);
    for (volatile int spin = 0; spin < 1000000; spin++)
        ;
    if (ioctl(pfd, PERF_EVENT_IOC_DISABLE, 0) != 0)
        return fail("PERF_EVENT_IOC_DISABLE", -1, errno);

    // 1. A scalar copy whose last four bytes land on the PROT_NONE page
    // tears the fixed u64 record: -1/EFAULT, never a short read of 4.
    char *end = area + page - 4;
    errno = 0;
    ssize_t ret = read(pfd, end, 8);
    int ret_err = errno;
    if (ret != -1 || ret_err != EFAULT)
        return fail("cross-page read must report -1/EFAULT", ret, ret_err);

    // The counting event stays readable: a clean copy succeeds.
    char buf[8];
    errno = 0;
    ssize_t full = read(pfd, buf, sizeof buf);
    if (full != 8)
        return fail("clean read after the tear must return 8", full, errno);

    // 2. The vectored entry point (readv) is all-or-error on the same
    // record: an iovec straddling into the PROT_NONE page reports EFAULT.
    struct iovec iov[2];
    iov[0].iov_base = area + page - 4;
    iov[0].iov_len = 4;
    iov[1].iov_base = area + page;
    iov[1].iov_len = 4;
    errno = 0;
    ssize_t torn = readv(pfd, iov, 2);
    if (torn != -1 || errno != EFAULT)
        return fail("cross-page readv must report -1/EFAULT", torn, errno);

    // readv control: a clean vectored copy returns 8.
    struct iovec clean_iov;
    clean_iov.iov_base = buf;
    clean_iov.iov_len = sizeof buf;
    errno = 0;
    ssize_t full_v = readv(pfd, &clean_iov, 1);
    if (full_v != 8)
        return fail("clean readv must return 8", full_v, errno);

    close(pfd);
    puts("perf-read-short-copy: PASS");
    return EXIT_SUCCESS;
}
