#define _GNU_SOURCE
#define _FILE_OFFSET_BITS 64
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

#ifndef POSIX_FADV_NORMAL
#define POSIX_FADV_NORMAL 0
#endif

#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#endif
#ifndef F_GET_SEALS
#define F_GET_SEALS 1034
#endif
#ifndef F_SEAL_SEAL
#define F_SEAL_SEAL    0x0001
#define F_SEAL_SHRINK  0x0002
#define F_SEAL_GROW    0x0004
#define F_SEAL_WRITE   0x0008
#endif
#ifndef F_SEAL_FUTURE_WRITE
#define F_SEAL_FUTURE_WRITE 0x0010
#endif
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001
#endif
#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 0x0002
#endif

static int memfd_create_sys(const char *name, unsigned int flags) {
    return (int)syscall(SYS_memfd_create, name, flags);
}

static int memfd_fixture(const char *name, size_t size,
                         const char *initial, size_t initial_len) {
    int fd = memfd_create_sys(name, MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) {
        return -1;
    }
    if (ftruncate(fd, (off_t)size) != 0) {
        int saved_errno = errno;
        close(fd);
        errno = saved_errno;
        return -1;
    }
    if (initial_len != 0 &&
        pwrite(fd, initial, initial_len, 0) != (ssize_t)initial_len) {
        int saved_errno = errno;
        close(fd);
        errno = saved_errno;
        return -1;
    }
    return fd;
}
static void test_memfd_reopen(void) {
    static const char payload[] = "snapshot";
    int original = memfd_fixture("reopen-snapshot", 8, payload, 8);
    int readonly = -1, writable = -1, duplicate = -1, reopened = -1, pathfd = -1;
    char path[64], actual[8];
    CHECK(original >= 0, "create anonymous snapshot inode for procfd reopen");
    if (original < 0) return;
    CHECK_RET(syscall(SYS_lseek, original, 3, SEEK_SET), 3,
              "position original before opening independent descriptions");
    snprintf(path, sizeof(path), "/proc/self/fd/%d", original);
    readonly = (int)syscall(SYS_openat, AT_FDCWD, path, O_RDONLY | O_CLOEXEC, 0);
    printf("MEMFD_REOPEN readonly=%d errno=%d\n", readonly, readonly < 0 ? errno : 0);
    CHECK(readonly >= 0, "reopen anonymous memfd read-only through procfd");
    if (readonly < 0) goto cleanup;
    CHECK_RET(syscall(SYS_read, readonly, actual, sizeof(actual)), 8,
              "reopened description starts at offset zero");
    CHECK(memcmp(actual, payload, sizeof(actual)) == 0,
          "reopened description reads the same inode contents");
    CHECK_RET(syscall(SYS_lseek, original, 0, SEEK_CUR), 3,
              "reopening and reading preserves original position");
    duplicate = (int)syscall(SYS_dup, readonly);
    CHECK(duplicate >= 0, "duplicate a reopened description");
    if (duplicate < 0) goto cleanup;
    CHECK_RET(syscall(SYS_lseek, duplicate, 2, SEEK_SET), 2,
              "seek through a duplicate of the reopened descriptor");
    CHECK_RET(syscall(SYS_lseek, readonly, 0, SEEK_CUR), 2,
              "dup continues to share the reopened open description");
    CHECK_RET(syscall(SYS_lseek, original, 0, SEEK_CUR), 3,
              "dup of reopened file still does not share original position");
    writable = (int)syscall(SYS_openat, AT_FDCWD, path,
                            O_RDWR | O_APPEND | O_CLOEXEC, 0);
    CHECK(writable >= 0, "reopen the same inode with independent writable flags");
    if (writable < 0) goto cleanup;
    int rwflags = (int)syscall(SYS_fcntl, writable, F_GETFL, 0);
    int oflags = (int)syscall(SYS_fcntl, original, F_GETFL, 0);
    CHECK((rwflags & (O_ACCMODE | O_APPEND)) == (O_RDWR | O_APPEND) &&
              (oflags & (O_ACCMODE | O_APPEND)) == O_RDWR,
          "access and append flags belong to each open description");
    CHECK_RET(syscall(SYS_fcntl, duplicate, F_SETFL, O_NONBLOCK), 0,
              "change status flags through a duplicate");
    CHECK((syscall(SYS_fcntl, readonly, F_GETFL, 0) & O_NONBLOCK) != 0 &&
              (syscall(SYS_fcntl, original, F_GETFL, 0) & O_NONBLOCK) == 0,
          "status flag sharing follows dup rather than inode identity");
    pathfd = (int)syscall(SYS_openat, AT_FDCWD, path, O_PATH | O_CLOEXEC, 0);
    CHECK(pathfd >= 0, "open a memfd path description");
    if (pathfd >= 0) {
        CHECK_ERR(syscall(SYS_fcntl, pathfd, F_GET_SEALS, 0), EBADF,
                  "O_PATH does not grant seal operations");
    }
    CHECK_RET(syscall(SYS_close, original), 0, "close the original memfd description");
    original = -1;
    snprintf(path, sizeof(path), "/proc/self/fd/%d", writable);
    reopened = (int)syscall(SYS_openat, AT_FDCWD, path, O_RDONLY | O_CLOEXEC, 0);
    CHECK(reopened >= 0, "reopen a surviving description after original close");
    CHECK_RET(syscall(SYS_fcntl, writable, F_ADD_SEALS,
                      F_SEAL_SHRINK | F_SEAL_GROW), 0,
              "add inode seals through a reopened writable description");
    CHECK(syscall(SYS_fcntl, readonly, F_GET_SEALS, 0) ==
              (F_SEAL_SHRINK | F_SEAL_GROW) &&
              syscall(SYS_fcntl, duplicate, F_GET_SEALS, 0) ==
              (F_SEAL_SHRINK | F_SEAL_GROW),
          "all descriptions and their duplicates observe shared inode seals");
    CHECK_ERR(syscall(SYS_fcntl, readonly, F_ADD_SEALS, F_SEAL_WRITE), EPERM,
              "read-only description cannot add seals");
    CHECK_ERR(syscall(SYS_write, readonly, "X", 1), EBADF,
              "read-only reopened description rejects sequential writes");
    CHECK_ERR(syscall(SYS_pwrite64, readonly, "X", 1, 0), EBADF,
              "read-only reopened description rejects positional writes");
    CHECK_ERR(syscall(SYS_ftruncate, readonly, 8), EINVAL,
              "read-only reopened description rejects truncate even without resize");
    CHECK_ERR(syscall(SYS_fallocate, readonly, 0, 0, 1), EBADF,
              "read-only reopened description rejects allocation");
    errno = 0;
    void *memory = (void *)syscall(SYS_mmap, 0, 8, PROT_READ | PROT_WRITE,
                                   MAP_SHARED, readonly, 0);
    CHECK(memory == MAP_FAILED && errno == EACCES,
          "read-only descriptor rejects a writable shared mapping");
    if (memory != MAP_FAILED) syscall(SYS_munmap, memory, 8);
    CHECK_RET(syscall(SYS_fcntl, writable, F_ADD_SEALS,
                      F_SEAL_FUTURE_WRITE | F_SEAL_SEAL), 0,
              "freeze the snapshot through the surviving writable description");
    CHECK_ERR(syscall(SYS_pwrite64, writable, "X", 1, 0), EPERM,
              "shared seal owner guards writes through every reopened descriptor");
    errno = 0;
    snprintf(path, sizeof(path), "/proc/self/fd/%d", pathfd);
    int truncated = (int)syscall(SYS_openat, AT_FDCWD, path, O_RDWR | O_TRUNC, 0);
    CHECK(truncated == -1 && errno == EPERM,
          "procfd reopen with truncation cannot bypass inode seals");
    if (truncated >= 0) close(truncated);
    memory = (void *)syscall(SYS_mmap, 0, 8, PROT_READ, MAP_SHARED, readonly, 0);
    CHECK(memory != MAP_FAILED, "map a sealed eight-byte snapshot read-only");
    if (memory != MAP_FAILED) {
        CHECK(memcmp(memory, payload, sizeof(actual)) == 0,
              "failed writes and truncation preserve the shared snapshot");
        CHECK_RET(syscall(SYS_munmap, memory, 8), 0, "release the snapshot mapping");
    }
cleanup:
    if (pathfd >= 0) close(pathfd);
    if (reopened >= 0) close(reopened);
    if (duplicate >= 0) close(duplicate);
    if (writable >= 0) close(writable);
    if (readonly >= 0) close(readonly);
    if (original >= 0) close(original);
}


int test_reopen(void)
{
    TEST_START("test reopen");
    test_memfd_reopen();
    TEST_DONE();
}
