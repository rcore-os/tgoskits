#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <unistd.h>

static int expect_mask(unsigned long expected)
{
    unsigned long mask = 0;
    long bytes = syscall(SYS_sched_getaffinity, 0, sizeof(mask), &mask);
    if (bytes == (long)sizeof(mask) && mask == expected)
        return 0;
    fprintf(stderr, "getaffinity returned %ld bytes, mask %#lx, expected %#lx\n",
            bytes, mask, expected);
    return 1;
}

int check_exclusive_affinity(void)
{
    const unsigned long shared = 1UL << 1;
    const unsigned long exclusive = 1UL << 2;
    const unsigned long mixed = shared | exclusive;
    if (expect_mask(0xb))
        return 1;
    if (syscall(SYS_sched_setaffinity, 0, sizeof(mixed), &mixed) != 0) {
        perror("mixed affinity");
        return 1;
    }
    if (expect_mask(shared))
        return 1;
    errno = 0;
    long ret = syscall(SYS_sched_setaffinity, 0, sizeof(exclusive), &exclusive);
    if (ret != -1 || errno != EINVAL) {
        fprintf(stderr, "exclusive affinity returned %ld, errno %d\n", ret, errno);
        return 1;
    }
    if (expect_mask(shared))
        return 1;
    puts("AFFINITY_PASSED");
    return 0;
}
