#include "test_framework.h"

#include <sched.h>
#include <sys/shm.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SHM_DEST
#define SHM_DEST 01000
#endif

static void check_status(int id, unsigned long count, int removed)
{
    struct shmid_ds status;
    long rc = syscall(SYS_shmctl, id, IPC_STAT, &status);
    CHECK(rc == 0, "read the live segment by ID");
    if (rc == 0) {
        if (removed) {
            /* The first IPC ABI field has different libc spellings. */
            key_t key;
            memcpy(&key, &status.shm_perm, sizeof(key));
            CHECK(key == IPC_PRIVATE, "removed segment no longer owns a public key");
        }
        CHECK(status.shm_nattch == count, "attachment count matches live mappings");
        CHECK(!!(status.shm_perm.mode & SHM_DEST) == removed,
              "SHM_DEST reflects deferred removal");
    }
}

static void check_namespace_switch(void)
{
    long rc = syscall(SYS_unshare, CLONE_NEWIPC);
    CHECK(rc == 0, "create an isolated IPC namespace");
    if (rc != 0)
        return;

    long id = syscall(SYS_shmget, IPC_PRIVATE, 8192, 0600);
    CHECK(id >= 0, "create a private two-page segment");
    if (id < 0)
        return;
    long address = syscall(SYS_shmat, id, NULL, 0);
    CHECK(address != -1, "attach before switching namespaces");
    CHECK_CLEANUP(syscall(SYS_shmctl, id, IPC_RMID, NULL) == 0, "mark private segment");
    if (address == -1)
        return;

    struct shm_info usage = {0};
    struct shmid_ds status;
    CHECK_RET(syscall(SYS_shmctl, 0, SHM_INFO, &usage), 0, "one segment at index zero");
    CHECK(usage.used_ids == 1 && usage.shm_tot == 2, "pending segment still counts");
    CHECK_RET(syscall(SYS_shmctl, 0, SHM_STAT, &status), id, "resolve live segment by index");
    CHECK_RET(syscall(SYS_unshare, CLONE_NEWIPC), 0, "switch IPC namespace");
    CHECK_RET(syscall(SYS_shmctl, 0, SHM_INFO, &usage), 0, "empty namespace returns zero");
    CHECK(usage.used_ids == 0 && usage.shm_tot == 0, "old segment is outside the new namespace");
    CHECK_ERR(syscall(SYS_shmctl, id, IPC_STAT, &status), EINVAL, "old ID is not visible");
    CHECK_CLEANUP(syscall(SYS_shmdt, address) == 0, "detach old mapping by address");
    CHECK_ERR(syscall(SYS_shmdt, address), EINVAL, "mapping is already detached");
}

int main(void)
{
    TEST_START("SysV shared memory lifetime");
    key_t key = 0x53000000 | (getpid() & 0xffffff);
    int flags = IPC_CREAT | IPC_EXCL | 0600;
    int id = syscall(SYS_shmget, key, 4096, flags);
    CHECK(id >= 0, "create an exclusive keyed segment");
    if (id < 0)
        TEST_DONE();

    volatile int *first = (void *)syscall(SYS_shmat, id, NULL, 0);
    CHECK(first != (void *)-1, "attach the original segment");
    long rc = syscall(SYS_shmctl, id, IPC_RMID, NULL);
    CHECK_CLEANUP(rc == 0, "unlink the original key");
    if (first == (void *)-1)
        TEST_DONE();
    if (rc != 0) {
        CHECK_CLEANUP(syscall(SYS_shmdt, first) == 0, "detach after failed removal");
        TEST_DONE();
    }

    check_status(id, 1, 1);
    struct shmid_ds status;
    rc = syscall(SYS_shmctl, id, IPC_STAT, &status);
    CHECK(rc == 0, "snapshot permissions before IPC_SET");
    if (rc == 0) {
        status.shm_perm.mode = 0400;
        CHECK_RET(syscall(SYS_shmctl, id, IPC_SET, &status), 0,
                  "change permissions without clearing deferred removal");
    }
    CHECK_ERR(syscall(SYS_shmget, key, 0, 0), ENOENT, "removed key is hidden");
    int replacement = syscall(SYS_shmget, key, 4096, flags);
    CHECK(replacement >= 0 && replacement != id, "reuse the key with a fresh ID");

    *first = 73;
    volatile int *second = (void *)syscall(SYS_shmat, id, NULL, SHM_RDONLY);
    CHECK(second != (void *)-1, "attach by ID while removal is pending");
    if (second != (void *)-1) {
        CHECK(*second == 73, "both attachments use the original backing");
        check_status(id, 2, 1);
        CHECK_CLEANUP(syscall(SYS_shmdt, second) == 0, "detach the second mapping");
    }
    CHECK_CLEANUP(syscall(SYS_shmdt, first) == 0, "detach the last mapping");
    CHECK_CLEANUP(syscall(SYS_shmctl, id, IPC_STAT, &status) == -1 && errno == EINVAL,
                  "last detach retires the original ID");

    if (replacement >= 0) {
        CHECK_RET(syscall(SYS_shmget, key, 0, 0), replacement, "replacement survives");
        const long exits[] = {SYS_exit, SYS_exit_group};
        for (int i = 0; i < 2; ++i) {
            pid_t child = fork();
            if (child == 0) {
                long address = syscall(SYS_shmat, replacement, NULL, 0);
                syscall(exits[i], address == -1);
                _exit(2);
            }
            CHECK(child > 0, "fork a new mapping owner");
            if (child > 0) {
                int result = 0;
                CHECK_CLEANUP(waitpid(child, &result, 0) == child, "reap mapping owner");
                CHECK(WIFEXITED(result) && WEXITSTATUS(result) == 0, "child attached");
                check_status(replacement, 0, 0);
            }
        }
        CHECK_CLEANUP(syscall(SYS_shmctl, replacement, IPC_RMID, NULL) == 0,
                      "remove the replacement");
    }
    check_namespace_switch();
    TEST_DONE();
}
