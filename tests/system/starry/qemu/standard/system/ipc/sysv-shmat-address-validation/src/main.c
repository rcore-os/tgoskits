#include "test_framework.h"

#include <stdint.h>
#include <sys/shm.h>
#include <sys/syscall.h>
#include <unistd.h>

#define PAGE_SIZE 4096

static int shm_id = -1;

static void check_rejected(void *addr, int flags, const char *msg)
{
    errno = 0;
    long result = syscall(SYS_shmat, shm_id, addr, flags);
    if (result != -1) {
        printf("  FAIL | %s:%d | %s | expected EINVAL got address %#lx\n",
               __FILE__, __LINE__, msg, (unsigned long)result);
        ++__fail;
        CHECK_CLEANUP(syscall(SYS_shmdt, (void *)result) == 0,
                      "detach unexpectedly accepted mapping");
        return;
    }
    CHECK(errno == EINVAL, msg);
}

int main(void)
{
    TEST_START("SysV shmat address and flag validation");
    shm_id = syscall(SYS_shmget, IPC_PRIVATE, PAGE_SIZE, 0600);
    CHECK(shm_id >= 0, "create a one-page private segment");
    if (shm_id < 0)
        TEST_DONE();
    long anchor = syscall(SYS_shmat, shm_id, NULL, 0);
    CHECK(anchor != -1, "attach an anchor mapping before marking for removal");
    CHECK_CLEANUP(syscall(SYS_shmctl, shm_id, IPC_RMID, NULL) == 0,
                  "mark private segment for removal");
    if (anchor == -1)
        TEST_DONE();

    void *base = (void *)(uintptr_t)0x40000000UL;

    check_rejected((void *)((uintptr_t)base + 1), 0,
                   "unaligned address without SHM_RND returns EINVAL");
    check_rejected((void *)((uintptr_t)base + 1), SHM_REMAP,
                   "unaligned address with SHM_REMAP and no SHM_RND returns EINVAL");
    check_rejected(NULL, SHM_REMAP,
                   "SHM_REMAP with NULL address returns EINVAL");
    check_rejected((void *)(uintptr_t)1, SHM_RND | SHM_REMAP,
                   "SHM_RND rounding below the first page with SHM_REMAP returns EINVAL");

    errno = 0;
    long rounded = syscall(SYS_shmat, shm_id, (void *)((uintptr_t)base + 1), SHM_RND);
    CHECK(rounded != -1 && ((uintptr_t)rounded & (PAGE_SIZE - 1)) == 0,
          "SHM_RND rounds the address down to a page boundary");
    if (rounded != -1)
        CHECK_CLEANUP(syscall(SYS_shmdt, (void *)rounded) == 0,
                      "detach rounded mapping");

    errno = 0;
    long aligned = syscall(SYS_shmat, shm_id, base, 0);
    CHECK(aligned != -1, "aligned address without SHM_RND is accepted");
    if (aligned != -1)
        CHECK_CLEANUP(syscall(SYS_shmdt, (void *)aligned) == 0,
                      "detach aligned mapping");

    CHECK_CLEANUP(syscall(SYS_shmdt, (void *)anchor) == 0, "detach anchor mapping");
    TEST_DONE();
}
