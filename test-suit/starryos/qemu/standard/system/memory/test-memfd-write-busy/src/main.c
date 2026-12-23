/* Shared memfd mapping and seal lifecycle. Linux i_mmap_writable counts
 * VM_SHARED | VM_MAYWRITE, including currently read-only mappings created
 * through writable descriptions. Splits, relocation and fork retain the
 * original permission envelope. */
#include "test_framework.h"
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#define F_GET_SEALS 1034
#endif
#ifndef F_SEAL_WRITE
#define F_SEAL_WRITE 0x0008
#endif
#ifndef F_SEAL_FUTURE_WRITE
#define F_SEAL_FUTURE_WRITE 0x0010
#endif
#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 0x0002
#endif
static const size_t page = 4096;

static int create_memfd(const char *name, size_t pages) {
    int fd = syscall(SYS_memfd_create, name, MFD_ALLOW_SEALING);
    CHECK(fd >= 0, "create sealable memfd");
    if (fd < 0) return -1;
    int rc = syscall(SYS_ftruncate, fd, pages * page);
    CHECK(rc == 0, "size memfd backing");
    if (rc != 0) { close(fd); return -1; }
    return fd;
}
static void *map_file(int fd, size_t pages, int prot, int flags) {
    void *p = (void *)syscall(SYS_mmap, NULL, pages * page, prot, flags, fd, 0);
    CHECK(p != MAP_FAILED, "create file mapping");
    return p;
}
static void test_write_eligibility(void) {
    int fd = create_memfd("mapping-eligibility", 3);
    if (fd < 0) return;
    char *p = map_file(fd, 3, PROT_READ | PROT_WRITE, MAP_SHARED);
    if (p == MAP_FAILED) { close(fd); return; }
    p[0] = 'L'; p[2 * page] = 'R';
    CHECK_ERR(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), EBUSY,
              "live writable shared mapping blocks F_SEAL_WRITE");
    CHECK(syscall(SYS_fcntl, fd, F_GET_SEALS, 0) == 0, "failed seal leaves mask unchanged");
    CHECK_RET(syscall(SYS_mprotect, p + page, page, PROT_READ), 0, "split and downgrade middle page");
    CHECK_RET(syscall(SYS_mprotect, p, 3 * page, PROT_READ), 0, "downgrade all fragments");
    CHECK_ERR(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), EBUSY,
              "read-only mapping from writable description still blocks seal");
    CHECK_RET(syscall(SYS_munmap, p + page, page), 0, "unmap interior page");
    CHECK_RET(syscall(SYS_munmap, p, page), 0, "unmap left fragment");
    CHECK_ERR(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), EBUSY,
              "remaining read-only fragment retains write eligibility");
    int rc = syscall(SYS_mprotect, p + 2 * page, page, PROT_READ | PROT_WRITE);
    CHECK(rc == 0, "upgrade surviving fragment using original maximum rights");
    if (rc == 0) p[2 * page] = 'S';
    CHECK_RET(syscall(SYS_munmap, p + 2 * page, page), 0, "unmap final fragment");
    CHECK_RET(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), 0,
              "write seal succeeds after all eligible mappings disappear");
    CHECK_ERR(syscall(SYS_mmap, NULL, page, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0), EPERM,
              "write seal rejects new writable mapping");
    char *sealed = map_file(fd, 1, PROT_READ, MAP_SHARED);
    if (sealed != MAP_FAILED) {
        CHECK_ERR(syscall(SYS_mprotect, sealed, page, PROT_READ | PROT_WRITE), EACCES,
                  "new sealed read-only mapping cannot acquire write eligibility");
        CHECK_RET(syscall(SYS_munmap, sealed, page), 0, "unmap sealed read-only view");
    }
    close(fd);
}
static void test_readonly_description(void) {
    int fd = create_memfd("readonly-description", 1);
    if (fd < 0) return;
    CHECK_RET(syscall(SYS_pwrite64, fd, "A", 1, 0), 1, "initialize shared content");
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
    int rofd = syscall(SYS_openat, AT_FDCWD, path, O_RDONLY, 0);
    CHECK(rofd >= 0, "reopen independent read-only description");
    if (rofd < 0) { close(fd); return; }
    char *ro = map_file(rofd, 1, PROT_READ, MAP_SHARED);
    if (ro == MAP_FAILED) { close(rofd); close(fd); return; }
    CHECK_RET(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), 0,
              "mapping from read-only description does not block write seal");
    CHECK_ERR(syscall(SYS_mprotect, ro, page, PROT_READ | PROT_WRITE), EACCES,
              "read-only description never grants shared write eligibility");
    CHECK(ro[0] == 'A', "read-only mapping retains shared content");
    char *private = map_file(rofd, 1, PROT_READ, MAP_PRIVATE);
    if (private != MAP_FAILED) {
        int rc = syscall(SYS_mprotect, private, page, PROT_READ | PROT_WRITE);
        CHECK(rc == 0, "private copy may become writable after write seal");
        if (rc == 0) {
            private[0] = 'P';
            CHECK(private[0] == 'P' && ro[0] == 'A', "private write preserves sealed shared content");
        }
        CHECK_RET(syscall(SYS_munmap, private, page), 0, "unmap private copy");
    }
    CHECK_RET(syscall(SYS_munmap, ro, page), 0, "unmap read-only description view");
    close(rofd); close(fd);
}
static void test_future_write_and_relocation(void) {
    int fd = create_memfd("future-write", 2);
    if (fd < 0) return;
    char *before = map_file(fd, 2, PROT_READ, MAP_SHARED);
    if (before == MAP_FAILED) { close(fd); return; }
    CHECK_ERR(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), EBUSY,
              "initially read-only mapping already blocks full write seal");
    CHECK_RET(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_FUTURE_WRITE), 0,
              "future-write seal permits existing eligible mappings");
    CHECK_ERR(syscall(SYS_pwrite64, fd, "F", 1, 0), EPERM, "future-write seal rejects description writes");
    CHECK_ERR(syscall(SYS_mmap, NULL, page, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0), EPERM,
              "future-write seal rejects new writable mapping");
    char *after = map_file(fd, 1, PROT_READ, MAP_SHARED);
    if (after != MAP_FAILED) {
        CHECK_ERR(syscall(SYS_mprotect, after, page, PROT_READ | PROT_WRITE), EACCES,
                  "mapping created after future-write seal cannot upgrade");
    }
    int rc = syscall(SYS_mprotect, before + page, page, PROT_READ | PROT_WRITE);
    CHECK(rc == 0, "preexisting read-only mapping may upgrade after future-write seal");
    if (rc == 0) before[page] = 'F';
    CHECK_RET(syscall(SYS_mprotect, before + page, page, PROT_READ), 0, "downgrade retains pre-seal eligibility");
    void *target = (void *)syscall(SYS_mmap, NULL, 2 * page, PROT_NONE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(target != MAP_FAILED, "reserve relocation target");
    if (target != MAP_FAILED) {
        void *moved = (void *)syscall(SYS_mremap, before, 2 * page, 2 * page,
                                     MREMAP_MAYMOVE | MREMAP_FIXED, target);
        CHECK(moved == target, "relocate pre-seal mapping without recapturing seal policy");
        if (moved == target) {
            before = moved;
            CHECK_ERR(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), EBUSY,
                      "relocated read-only mapping still blocks full write seal");
            rc = syscall(SYS_mprotect, before, page, PROT_READ | PROT_WRITE);
            CHECK(rc == 0, "relocated pre-seal mapping retains upgrade capability");
            if (rc == 0) before[0] = 'M';
        } else {
            CHECK_RET(syscall(SYS_munmap, target, 2 * page), 0, "release unused target");
        }
    }
    CHECK_RET(syscall(SYS_munmap, before, 2 * page), 0, "remove all pre-seal mappings");
    CHECK_RET(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), 0,
              "noneligible post-seal view does not prevent full write seal");
    if (after != MAP_FAILED) CHECK_RET(syscall(SYS_munmap, after, page), 0, "unmap post-seal view");
    close(fd);
}
static void test_fork_inheritance(void) {
    int fd = create_memfd("fork-eligibility", 1);
    if (fd < 0) return;
    char *p = map_file(fd, 1, PROT_READ, MAP_SHARED);
    if (p == MAP_FAILED) { close(fd); return; }
    CHECK_RET(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_FUTURE_WRITE), 0,
              "seal future writes before inheriting existing eligible mapping");
    int ready[2], release[2];
    if (pipe(ready) != 0) { CHECK(0, "create child ready pipe"); munmap(p, page); close(fd); return; }
    if (pipe(release) != 0) {
        CHECK(0, "create child release pipe"); close(ready[0]); close(ready[1]);
        munmap(p, page); close(fd); return;
    }
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        close(ready[0]); close(release[1]);
        int ok = syscall(SYS_mprotect, p, page, PROT_READ | PROT_WRITE) == 0;
        if (ok) p[0] = 'C';
        char byte = ok ? '1' : '0';
        if (write(ready[1], &byte, 1) != 1) _exit(2);
        if (read(release[0], &byte, 1) != 1) _exit(3);
        _exit(ok && syscall(SYS_munmap, p, page) == 0 ? 0 : 4);
    }
    CHECK(child >= 0, "fork shared mapping owner");
    close(ready[1]); close(release[0]);
    if (child > 0) {
        char byte = 0;
        CHECK(read(ready[0], &byte, 1) == 1 && byte == '1',
              "child inherits pre-seal write eligibility and writes shared page");
        CHECK_RET(syscall(SYS_munmap, p, page), 0, "remove parent mapping");
        CHECK_ERR(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), EBUSY,
                  "child mapping alone keeps full write seal busy");
        CHECK(write(release[1], "x", 1) == 1, "release child after seal check");
        int status = 0;
        CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "child releases inherited mapping and exits successfully");
        CHECK_RET(syscall(SYS_fcntl, fd, F_ADD_SEALS, F_SEAL_WRITE), 0,
                  "retired child no longer blocks full write seal");
    } else {
        munmap(p, page);
    }
    close(ready[0]); close(release[1]); close(fd);
}
static void test_replacement_and_permission_prefix(void) {
    int a = create_memfd("replacement-original", 3);
    int b = create_memfd("replacement-new", 1);
    if (a < 0 || b < 0) { if (a >= 0) close(a); if (b >= 0) close(b); return; }
    char *p = map_file(a, 3, PROT_READ, MAP_SHARED);
    if (p == MAP_FAILED) { close(a); close(b); return; }
    void *middle = (void *)syscall(SYS_mmap, p + page, page, PROT_READ,
                                  MAP_SHARED | MAP_FIXED, b, 0);
    CHECK(middle == p + page, "replace interior page with another inode mapping");
    if (middle != p + page) { munmap(p, 3 * page); close(a); close(b); return; }
    CHECK_ERR(syscall(SYS_fcntl, a, F_ADD_SEALS, F_SEAL_WRITE), EBUSY,
              "replacement retains original inode eligibility on both sides");
    CHECK_ERR(syscall(SYS_fcntl, b, F_ADD_SEALS, F_SEAL_WRITE), EBUSY,
              "replacement registers new inode eligibility");
    CHECK_RET(syscall(SYS_fcntl, b, F_ADD_SEALS, F_SEAL_FUTURE_WRITE), 0,
              "add future-write seal before same-inode replacement");
    middle = (void *)syscall(SYS_mmap, p + page, page, PROT_READ,
                             MAP_SHARED | MAP_FIXED, b, 0);
    CHECK(middle == p + page, "replace old eligible view with a post-seal view");
    CHECK_RET(syscall(SYS_fcntl, b, F_ADD_SEALS, F_SEAL_WRITE), 0,
              "same-inode replacement removes only its former eligibility");
    CHECK_ERR(syscall(SYS_mprotect, p, 3 * page, PROT_READ | PROT_WRITE), EACCES,
              "mixed permission range stops at noneligible middle VMA");
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) { p[0] = 'P'; _exit(0); }
    CHECK(child >= 0, "inspect committed protection prefix in independent child");
    if (child > 0) {
        int status = 0;
        CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "earlier VMA remains writable after later mprotect denial");
        char value = 0;
        CHECK(syscall(SYS_pread64, a, &value, 1, 0) == 1 && value == 'P',
              "committed prefix writes original shared inode");
    }
    CHECK_RET(syscall(SYS_munmap, p, page), 0, "remove writable prefix");
    CHECK_ERR(syscall(SYS_fcntl, a, F_ADD_SEALS, F_SEAL_WRITE), EBUSY,
              "untouched read-only suffix still owns write eligibility");
    CHECK_RET(syscall(SYS_munmap, p + 2 * page, page), 0, "remove original read-only suffix");
    CHECK_RET(syscall(SYS_fcntl, a, F_ADD_SEALS, F_SEAL_WRITE), 0,
              "unmapped original inode has no stale replacement count");
    CHECK_ERR(syscall(SYS_mprotect, p + page, page, PROT_READ | PROT_WRITE), EACCES,
              "sealed replacement keeps its own permission envelope");
    CHECK_RET(syscall(SYS_munmap, p + page, page), 0, "remove final replacement view");
    close(a); close(b);
}
int test_reopen(void);

int main(void) {
    TEST_START("memfd-write-busy");
    CHECK_RET(test_reopen(), 0, "reopen");
    test_write_eligibility();
    test_readonly_description();
    test_future_write_and_relocation();
    test_fork_inheritance();
    test_replacement_and_permission_prefix();
    TEST_DONE();
}
