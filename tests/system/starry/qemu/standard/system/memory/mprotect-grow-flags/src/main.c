#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <stdint.h>
#include <sys/mman.h>
#include <unistd.h>

int main(void)
{
    TEST_START("mprotect PROT_GROWSDOWN/PROT_GROWSUP semantics");

    long page_size = sysconf(_SC_PAGESIZE);
    CHECK(page_size > 0, "query page size");
    if (page_size <= 0)
        TEST_DONE();

    size_t pgsz = (size_t)page_size;
    void *base = mmap(NULL, 2 * pgsz, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(base != MAP_FAILED, "mmap two contiguous anonymous pages");
    if (base == MAP_FAILED)
        TEST_DONE();

    /* length == 0 is a no-op before VMA flag checks, unless both grow flags are set. */
    CHECK_RET(mprotect(base, 0, PROT_READ | PROT_GROWSDOWN), 0,
              "length=0 with PROT_GROWSDOWN succeeds");
    CHECK_RET(mprotect(base, 0, PROT_READ | PROT_GROWSUP), 0,
              "length=0 with PROT_GROWSUP succeeds");
    CHECK_ERR(mprotect(base, 0, PROT_READ | PROT_GROWSDOWN | PROT_GROWSUP), EINVAL,
              "PROT_GROWSDOWN | PROT_GROWSUP fails with EINVAL even for length=0");

    /* Non-growable mappings must reject PROT_GROWSDOWN and PROT_GROWSUP with EINVAL. */
    CHECK_ERR(mprotect(base, pgsz, PROT_READ | PROT_GROWSDOWN), EINVAL,
              "PROT_GROWSDOWN on normal VMA fails with EINVAL");
    CHECK_ERR(mprotect(base, pgsz, PROT_READ | PROT_GROWSUP), EINVAL,
              "PROT_GROWSUP on normal VMA fails with EINVAL");

    /* Existing protection must remain unchanged after rejected mprotect calls. */
    volatile char *probe1 = (volatile char *)base;
    *probe1 = 42;
    CHECK(*probe1 == 42, "first page remains writable after rejected mprotect");

    /* Unmap page 0 to form a deterministic [unmapped_gap, mapped_vma] two-page range. */
    CHECK_CLEANUP(munmap(base, pgsz) == 0, "munmap first page to create leading gap");
    void *page2 = (void *)((uintptr_t)base + pgsz);

    /* Range covering only the unmapped gap has no VMA, so both grow flags return ENOMEM. */
    CHECK_ERR(mprotect(base, pgsz, PROT_READ | PROT_GROWSDOWN), ENOMEM,
              "PROT_GROWSDOWN on pure unmapped gap fails with ENOMEM");
    CHECK_ERR(mprotect(base, pgsz, PROT_READ | PROT_GROWSUP), ENOMEM,
              "PROT_GROWSUP on pure unmapped gap fails with ENOMEM");

    /* Range [gap, mapped_vma] finds page2: GROWSDOWN -> EINVAL, GROWSUP -> ENOMEM. */
    CHECK_ERR(mprotect(base, 2 * pgsz, PROT_READ | PROT_GROWSDOWN), EINVAL,
              "PROT_GROWSDOWN across [gap, normal_vma] fails with EINVAL");
    volatile char *probe2 = (volatile char *)page2;
    *probe2 = 99;
    CHECK(*probe2 == 99, "second page remains writable after GROWSDOWN rejection");

    CHECK_ERR(mprotect(base, 2 * pgsz, PROT_READ | PROT_GROWSUP), ENOMEM,
              "PROT_GROWSUP across [gap, normal_vma] fails with ENOMEM");
    *probe2 = 100;
    CHECK(*probe2 == 100, "second page remains writable after GROWSUP rejection");

    CHECK_CLEANUP(munmap(page2, pgsz) == 0, "munmap remaining second page");

    /* Fully unmapped two-page range reports ENOMEM for both flags. */
    CHECK_ERR(mprotect(base, 2 * pgsz, PROT_READ | PROT_GROWSDOWN), ENOMEM,
              "PROT_GROWSDOWN on fully unmapped range fails with ENOMEM");
    CHECK_ERR(mprotect(base, 2 * pgsz, PROT_READ | PROT_GROWSUP), ENOMEM,
              "PROT_GROWSUP on fully unmapped range fails with ENOMEM");

    TEST_DONE();
}
