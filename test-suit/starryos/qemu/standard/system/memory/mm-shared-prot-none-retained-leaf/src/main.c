/*
 * mm-shared-prot-none-retained-leaf — a materialized MAP_SHARED page whose
 * translation was cleared by mprotect(PROT_NONE) must still count as real
 * address-space state for every mutation gate.
 *
 * ground truth: Linux v7.2 mm/mprotect.c, mm/mmap.c, mm/mremap.c and
 * kernel/fork.c: PROT_NONE drops the access bits but keeps the VMA and its
 * backing; munmap, mprotect, mremap shrink and fixed replacement,
 * MAP_FIXED replacement and fork/clone all observe that retained mapping
 * as present state of the address space, and MAP_SHARED copies keep
 * pointing at the same backing.
 *
 * StarryOS regression: SharedBackend validated leaves through the hardware
 * translation view (query), which reports a retained non-present leaf as
 * NotMapped and made each gate below fail with EINVAL (and poisoned the
 * next fault into SIGBUS). The occupancy view (query_occupied) is the fix;
 * every phase fails on the pre-fix kernel.
 */

#include "test_framework.h"

#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_clone3
#define SYS_clone3 435
#endif

enum { PAGE_SIZE = 4096 };

#define MAGIC_BEFORE 0x5A5A1234u
#define MAGIC_AFTER 0xA1B2C3D4u

struct clone_args {
    uint64_t flags;
    uint64_t pidfd;
    uint64_t child_tid;
    uint64_t parent_tid;
    uint64_t exit_signal;
    uint64_t stack;
    uint64_t stack_size;
    uint64_t tls;
    uint64_t set_tid;
    uint64_t set_tid_size;
    uint64_t cgroup;
};

/* Map MAP_SHARED anonymous pages, fault them in, then clear translation
 * with mprotect(PROT_NONE) so the leaves are retained but non-present. */
static void *make_shared_prot_none(size_t len)
{
    void *page = mmap(NULL, len, PROT_READ | PROT_WRITE,
                      MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (page == MAP_FAILED)
        return NULL;
    for (size_t off = 0; off < len; off += PAGE_SIZE)
        *(volatile uint32_t *)((char *)page + off) = MAGIC_BEFORE;
    if (mprotect(page, len, PROT_NONE) != 0) {
        munmap(page, len);
        return NULL;
    }
    return page;
}

/* Child half of the clone phases: wait for the parent's publication,
 * restore translation on the copied leaf (the clone_map output), then
 * verify the shared backing carries the parent's new content.
 * Communicates failures to the parent through the exit code. */
static int child_restore_and_verify(int sync_rd, void *page)
{
    char byte;
    if (read(sync_rd, &byte, 1) != 1)
        return 2;
    close(sync_rd);
    if (mprotect(page, PAGE_SIZE, PROT_READ | PROT_WRITE) != 0)
        return 3;
    if (*(volatile uint32_t *)page != MAGIC_AFTER)
        return 4;
    return 0;
}

/* Parent half: restore translation on its own retained leaf, publish new
 * content into the shared backing, release the child, then reap it. */
static void parent_publish_and_reap(int sync_wr, void *page, pid_t child)
{
    int restored = mprotect(page, PAGE_SIZE, PROT_READ | PROT_WRITE) == 0;
    CHECK(restored, "parent mprotect(RW) over retained leaf");
    if (restored)
        *(volatile uint32_t *)page = MAGIC_AFTER;
    CHECK(write(sync_wr, "x", 1) == 1, "release the waiting child");
    close(sync_wr);
    int status = 0;
    CHECK(waitpid(child, &status, 0) == child, "reap the clone child");
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "child restored its copied leaf and saw the shared content");
}

static void phase_mprotect_restore(void)
{
    printf("\n--- Phase 1: mprotect restore over retained leaf ---\n");
    void *page = make_shared_prot_none(PAGE_SIZE);
    CHECK(page != NULL, "setup: materialized MAP_SHARED page at PROT_NONE");
    if (page == NULL)
        return;

    int restored = mprotect(page, PAGE_SIZE, PROT_READ | PROT_WRITE) == 0;
    CHECK(restored, "mprotect(RW) over retained leaf must succeed");
    if (restored)
        CHECK(*(volatile uint32_t *)page == MAGIC_BEFORE,
              "backing content survives the PROT_NONE round trip");
    CHECK(mprotect(page, PAGE_SIZE, PROT_NONE) == 0,
          "re-establish the PROT_NONE retained leaf");

    pid_t child = fork();
    if (child == 0) {
        volatile uint32_t sink = *(volatile uint32_t *)page;
        (void)sink;
        _exit(9); /* reachable only when the fault did not happen */
    }
    CHECK(child > 0, "fork for the PROT_NONE fault probe");
    if (child > 0) {
        int status = 0;
        waitpid(child, &status, 0);
        CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV,
              "access to the retained PROT_NONE page faults with SIGSEGV");
    }
    CHECK(munmap(page, PAGE_SIZE) == 0, "cleanup munmap");
}

static void phase_munmap(void)
{
    printf("\n--- Phase 2: munmap of retained leaf ---\n");
    void *page = make_shared_prot_none(PAGE_SIZE);
    CHECK(page != NULL, "setup: materialized MAP_SHARED page at PROT_NONE");
    if (page == NULL)
        return;
    CHECK(munmap(page, PAGE_SIZE) == 0,
          "munmap accepts the retained non-present leaf");
}

static void phase_mremap_shrink(void)
{
    printf("\n--- Phase 3: mremap shrink over retained leaves ---\n");
    void *page = make_shared_prot_none(2 * PAGE_SIZE);
    CHECK(page != NULL, "setup: two materialized pages at PROT_NONE");
    if (page == NULL)
        return;
    void *moved = mremap(page, 2 * PAGE_SIZE, PAGE_SIZE, 0);
    CHECK(moved == page, "mremap shrink keeps the base address");
    CHECK(munmap(page, PAGE_SIZE) == 0, "cleanup munmap of shrunk mapping");
}

static void phase_mremap_fixed_replace(void)
{
    printf("\n--- Phase 4: mremap MREMAP_FIXED onto retained leaf ---\n");
    void *target = make_shared_prot_none(PAGE_SIZE);
    void *source = make_shared_prot_none(PAGE_SIZE);
    CHECK(target != NULL && source != NULL,
          "setup: two materialized pages at PROT_NONE");
    if (target == NULL || source == NULL) {
        if (target != NULL)
            munmap(target, PAGE_SIZE);
        if (source != NULL)
            munmap(source, PAGE_SIZE);
        return;
    }
    void *moved = mremap(source, PAGE_SIZE, PAGE_SIZE,
                         MREMAP_MAYMOVE | MREMAP_FIXED, target);
    CHECK(moved == target,
          "mremap FIXED unmaps the retained target and lands on it");
    if (moved == target) {
        CHECK(munmap(target, PAGE_SIZE) == 0, "cleanup munmap of moved mapping");
    } else {
        /* The move failed, so both original mappings are still in place. */
        munmap(source, PAGE_SIZE);
        munmap(target, PAGE_SIZE);
    }
}

static void phase_map_fixed(void)
{
    printf("\n--- Phase 5: MAP_FIXED replacement of retained leaf ---\n");
    void *page = make_shared_prot_none(PAGE_SIZE);
    CHECK(page != NULL, "setup: materialized MAP_SHARED page at PROT_NONE");
    if (page == NULL)
        return;
    void *fresh = mmap(page, PAGE_SIZE, PROT_READ | PROT_WRITE,
                       MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(fresh == page, "MAP_FIXED replaces the retained mapping");
    if (fresh == page) {
        *(volatile uint32_t *)fresh = MAGIC_AFTER;
        CHECK(*(volatile uint32_t *)fresh == MAGIC_AFTER,
              "replacement is a usable private page");
        CHECK(munmap(page, PAGE_SIZE) == 0, "cleanup munmap");
    }
}

/* One spawn variant for fork(2) and clone3(2): both reach the kernel's
 * copy-mm path without CLONE_VM, which is what clones the retained leaf.
 * On RISC-V, libc fork(2) itself enters through the clone syscall, so the
 * pair covers the clone and clone3 entries of the review matrix. */
static void phase_clone_copy(int use_clone3, const char *name)
{
    printf("\n--- Phase %s: clone copies retained leaf, child restores ---\n",
           name);
    void *page = make_shared_prot_none(PAGE_SIZE);
    CHECK(page != NULL, "setup: materialized MAP_SHARED page at PROT_NONE");
    if (page == NULL)
        return;

    int sync[2];
    if (pipe(sync) != 0) {
        CHECK(0, "create the sync pipe");
        munmap(page, PAGE_SIZE);
        return;
    }

    long spawned;
    if (use_clone3) {
        struct clone_args args;
        memset(&args, 0, sizeof(args));
        args.exit_signal = SIGCHLD;
        spawned = syscall(SYS_clone3, &args, sizeof(args));
    } else {
        spawned = fork();
    }

    if (spawned == 0) {
        int code = child_restore_and_verify(sync[0], page);
        close(sync[1]);
        _exit(code);
    }
    /* Parent-side check only: the child exits before reaching this line. */
    CHECK(spawned > 0,
          use_clone3 ? "clone3 over the retained shared leaf"
                     : "fork over the retained shared leaf");
    if (spawned > 0) {
        close(sync[0]);
        parent_publish_and_reap(sync[1], page, (pid_t)spawned);
    } else {
        close(sync[0]);
        close(sync[1]);
    }
    CHECK(munmap(page, PAGE_SIZE) == 0, "cleanup munmap");
}

int main(void)
{
    TEST_START("mm-shared-prot-none-retained-leaf");

    phase_mprotect_restore();
    phase_munmap();
    phase_mremap_shrink();
    phase_mremap_fixed_replace();
    phase_map_fixed();
    phase_clone_copy(0, "6 fork");
    phase_clone_copy(1, "7 clone3");

    TEST_DONE();
}
