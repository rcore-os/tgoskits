#include "test_framework.h"

#include <signal.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define IOCB_CMD_NOOP 6
#define KERNEL_SIGSET_SIZE 8

typedef unsigned long aio_context_t;

struct io_event {
    uint64_t data;
    uint64_t obj;
    int64_t res;
    int64_t res2;
};

struct iocb {
    uint64_t aio_data;
    uint32_t aio_key;
    uint32_t aio_rw_flags;
    uint16_t aio_lio_opcode;
    int16_t aio_reqprio;
    uint32_t aio_fildes;
    uint64_t aio_buf;
    uint64_t aio_nbytes;
    int64_t aio_offset;
    uint64_t aio_reserved2;
    uint32_t aio_flags;
    uint32_t aio_resfd;
};

struct aio_sigset_arg {
    const sigset_t *sigmask;
    size_t sigsetsize;
};

static void test_aio_read_completion_after_fd_close(void)
{
    static char buffer[8];
    static const char expected[] = "aio-data";
    const size_t expected_len = sizeof(expected) - 1;
    int fd = (int)syscall(SYS_memfd_create, "aio-read-owner", 0);
    CHECK(fd >= 0, "create AIO read source");
    if (fd < 0)
        return;
    CHECK_RET(write(fd, expected, expected_len), (ssize_t)expected_len,
              "initialize AIO read source");
    aio_context_t ctx = 0;
    CHECK_RET(syscall(SYS_io_setup, 4, &ctx), 0, "create read completion context");
    if (ctx == 0) {
        close(fd);
        return;
    }
    memset(buffer, 0, sizeof(buffer));
    struct iocb cb = {0};
    cb.aio_data = 0x3344;
    cb.aio_lio_opcode = 0; /* IOCB_CMD_PREAD */
    cb.aio_fildes = (uint32_t)fd;
    cb.aio_buf = (uint64_t)(uintptr_t)buffer;
    cb.aio_nbytes = sizeof(buffer);
    struct iocb *requests[] = {&cb};
    long submitted = syscall(SYS_io_submit, ctx, 1, requests);
    CHECK(submitted == 1, "submit real AIO read");
    CHECK_RET(close(fd), 0, "close fd after request owns the source");
    if (submitted == 1) {
        struct io_event event = {0};
        struct timespec timeout = {1, 0};
        CHECK_RET(syscall(SYS_io_getevents, ctx, 1, 1, &event, &timeout), 1,
                  "io_getevents returns real read completion");
        CHECK(event.data == cb.aio_data && event.obj == (uint64_t)(uintptr_t)&cb,
              "completion retains request identity");
        CHECK(event.res == sizeof(buffer) && event.res2 == 0,
              "completion reports exact byte count");
        CHECK(memcmp(buffer, expected, sizeof(buffer)) == 0,
              "request wrote the caller's address space after fd close");
    }
    CHECK_RET(syscall(SYS_io_destroy, ctx), 0, "retire completed read context");
}

/* Linux fs/aio.c aio_read goes through read_iter: a torn user destination
 * short-counts (copy_to_iter returns the delivered prefix as the success
 * result), and only zero delivery reports EFAULT.  The staged write-back
 * must keep that contract. */
static void test_aio_torn_read_short_counts(void)
{
    static const char expected[] = "aio-data";
    const size_t expected_len = sizeof(expected) - 1;
    int fd = (int)syscall(SYS_memfd_create, "aio-torn-read", 0);
    CHECK(fd >= 0, "create torn-read source");
    if (fd < 0)
        return;
    CHECK_RET(write(fd, expected, expected_len), (ssize_t)expected_len,
              "initialize torn-read source");
    long page = sysconf(_SC_PAGESIZE);
    char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (area == MAP_FAILED ||
        mprotect(area + page, (size_t)page, PROT_NONE) != 0) {
        CHECK(0, "map the torn destination (mmap/mprotect failed)");
        close(fd);
        return;
    }
    char *dst = area + page - 4; /* 4 good bytes, then the protected page */
    memset(area, 0, (size_t)page);
    aio_context_t ctx = 0;
    CHECK_RET(syscall(SYS_io_setup, 4, &ctx), 0, "create torn-read context");
    if (ctx != 0) {
        struct iocb cb = {0};
        cb.aio_data = 0x5566;
        cb.aio_lio_opcode = 0; /* IOCB_CMD_PREAD */
        cb.aio_fildes = (uint32_t)fd;
        cb.aio_buf = (uint64_t)(uintptr_t)dst;
        cb.aio_nbytes = 8;
        struct iocb *requests[] = {&cb};
        long submitted = syscall(SYS_io_submit, ctx, 1, requests);
        CHECK(submitted == 1, "submit the torn AIO read");
        if (submitted == 1) {
            struct io_event event = {0};
            struct timespec timeout = {1, 0};
            CHECK_RET(syscall(SYS_io_getevents, ctx, 1, 1, &event, &timeout), 1,
                      "torn read completes");
            CHECK(event.res == 4 && event.res2 == 0,
                  "torn read reports the delivered prefix as the count");
            CHECK(memcmp(dst, expected, 4) == 0,
                  "delivered prefix landed in the caller's address space");
        }
        CHECK_RET(syscall(SYS_io_destroy, ctx), 0, "retire torn-read context");
    }
    close(fd);
    munmap(area, (size_t)page * 2);
}

/* Linux import_ubuf clamps the request length to MAX_RW_COUNT
 * (0x7ffff000) before any transfer, and fs/aio.c aio_read streams through
 * the user iterator: probe H1/H5 show a huge aio_nbytes is accepted and
 * completes with the clamped/file-sized count — never a giant kernel
 * allocation (review 6478772524 blocker 1). */
static void test_aio_import_clamps_huge_nbytes(void)
{
    static const char expected[] = "aio-data";
    const size_t expected_len = sizeof(expected) - 1;
    int fd = (int)syscall(SYS_memfd_create, "aio-huge-nbytes", 0);
    CHECK(fd >= 0, "create huge-nbytes read source");
    if (fd < 0)
        return;
    CHECK_RET(write(fd, expected, expected_len), (ssize_t)expected_len,
              "initialize huge-nbytes read source");
    static char buffer[8];
    aio_context_t ctx = 0;
    CHECK_RET(syscall(SYS_io_setup, 4, &ctx), 0, "create huge-nbytes context");
    if (ctx != 0) {
        struct iocb cb = {0};
        cb.aio_data = 0x7788;
        cb.aio_lio_opcode = 0; /* IOCB_CMD_PREAD */
        cb.aio_fildes = (uint32_t)fd;
        cb.aio_buf = (uint64_t)(uintptr_t)buffer;
        cb.aio_nbytes = (uint64_t)1 << 40;
        struct iocb *requests[] = {&cb};
        long submitted = syscall(SYS_io_submit, ctx, 1, requests);
        CHECK(submitted == 1, "huge aio_nbytes is accepted at submit");
        if (submitted == 1) {
            struct io_event event = {0};
            struct timespec timeout = {2, 0};
            CHECK_RET(syscall(SYS_io_getevents, ctx, 1, 1, &event, &timeout), 1,
                      "huge aio_nbytes completes without a giant allocation");
            CHECK(event.res == (ssize_t)expected_len && event.res2 == 0,
                  "huge aio_nbytes transfers the clamped file-sized count");
            CHECK(memcmp(buffer, expected, expected_len) == 0,
                  "huge aio_nbytes filled the user buffer");
        }
        /* The clamp boundary itself: MAX_RW_COUNT + 1 behaves the same. */
        memset(buffer, 0, sizeof(buffer));
        memset(&cb, 0, sizeof(cb));
        cb.aio_data = 0x7799;
        cb.aio_lio_opcode = 0; /* IOCB_CMD_PREAD */
        cb.aio_fildes = (uint32_t)fd;
        cb.aio_buf = (uint64_t)(uintptr_t)buffer;
        cb.aio_nbytes = 0x7ffff000ULL + 1;
        cb.aio_offset = 0;
        submitted = syscall(SYS_io_submit, ctx, 1, requests);
        CHECK(submitted == 1, "MAX_RW_COUNT + 1 is accepted at submit");
        if (submitted == 1) {
            struct io_event event = {0};
            struct timespec timeout = {2, 0};
            CHECK_RET(syscall(SYS_io_getevents, ctx, 1, 1, &event, &timeout), 1,
                      "MAX_RW_COUNT + 1 completes");
            CHECK(event.res == (ssize_t)expected_len && event.res2 == 0,
                  "MAX_RW_COUNT + 1 transfers the clamped file-sized count");
        }
        CHECK_RET(syscall(SYS_io_destroy, ctx), 0, "retire huge-nbytes context");
    }
    close(fd);
}

/* Linux access_ok rejects kernel-segment addresses at import — probe H7:
 * io_submit itself fails with EFAULT (a mapping fault on a user-range
 * address is the deferred case, probe A2/Z2). */
static void test_aio_import_rejects_kernel_range_at_submit(void)
{
    int fd = (int)syscall(SYS_memfd_create, "aio-kernel-range", 0);
    CHECK(fd >= 0, "create kernel-range read source");
    if (fd < 0)
        return;
    static const char expected[] = "aio-data";
    CHECK_RET(write(fd, expected, sizeof(expected) - 1), (ssize_t)(sizeof(expected) - 1),
              "initialize kernel-range read source");
    aio_context_t ctx = 0;
    CHECK_RET(syscall(SYS_io_setup, 4, &ctx), 0, "create kernel-range context");
    if (ctx != 0) {
        struct iocb cb = {0};
        cb.aio_data = 0x77aa;
        cb.aio_lio_opcode = 0; /* IOCB_CMD_PREAD */
        cb.aio_fildes = (uint32_t)fd;
        cb.aio_buf = 0xffff800000000000ULL;
        cb.aio_nbytes = 8;
        struct iocb *requests[] = {&cb};
        CHECK_ERR(syscall(SYS_io_submit, ctx, 1, requests), EFAULT,
                  "kernel-segment destination is rejected at submit");
        /* A wrapping range is rejected the same way (probe H8). */
        cb.aio_buf = ~0ULL - 4;
        cb.aio_nbytes = 0x7ffff000ULL;
        CHECK_ERR(syscall(SYS_io_submit, ctx, 1, requests), EFAULT,
                  "wrapping destination range is rejected at submit");
        /* A zero-length request with a kernel-segment buffer is rejected
         * too (probe Z6). */
        cb.aio_buf = 0xffff800000000000ULL;
        cb.aio_nbytes = 0;
        CHECK_ERR(syscall(SYS_io_submit, ctx, 1, requests), EFAULT,
                  "kernel-segment buffer is rejected even for zero length");
        CHECK_RET(syscall(SYS_io_destroy, ctx), 0, "retire kernel-range context");
    }
    close(fd);
}

/* Linux filemap_read returns `already_read ? already_read : error`: zero
 * delivery with data available is -EFAULT, while EOF and zero-length
 * requests complete with 0 (probes Z1b/Z2/Z4). */
static void test_aio_zero_delivery_is_efault(void)
{
    static const char expected[] = "aio-data";
    const size_t expected_len = sizeof(expected) - 1;
    int fd = (int)syscall(SYS_memfd_create, "aio-zero-delivery", 0);
    CHECK(fd >= 0, "create zero-delivery read source");
    if (fd < 0)
        return;
    CHECK_RET(write(fd, expected, expected_len), (ssize_t)expected_len,
              "initialize zero-delivery read source");
    aio_context_t ctx = 0;
    CHECK_RET(syscall(SYS_io_setup, 4, &ctx), 0, "create zero-delivery context");
    if (ctx != 0) {
        /* Fully unmapped user-range destination: nothing can land. */
        struct iocb cb = {0};
        cb.aio_data = 0x77bb;
        cb.aio_lio_opcode = 0; /* IOCB_CMD_PREAD */
        cb.aio_fildes = (uint32_t)fd;
        cb.aio_buf = 0x10;
        cb.aio_nbytes = 8;
        struct iocb *requests[] = {&cb};
        long submitted = syscall(SYS_io_submit, ctx, 1, requests);
        CHECK(submitted == 1, "unmapped user-range destination still submits");
        if (submitted == 1) {
            struct io_event event = {0};
            struct timespec timeout = {1, 0};
            CHECK_RET(syscall(SYS_io_getevents, ctx, 1, 1, &event, &timeout), 1,
                      "zero-delivery read completes");
            CHECK(event.res == -EFAULT && event.res2 == 0,
                  "zero delivery with data available reports -EFAULT, not 0");
        }
        /* EOF zero delivery is success 0 (probe Z1b): read at the end of
         * the source with the same unmapped destination. */
        memset(&cb, 0, sizeof(cb));
        cb.aio_data = 0x77cc;
        cb.aio_lio_opcode = 0; /* IOCB_CMD_PREAD */
        cb.aio_fildes = (uint32_t)fd;
        cb.aio_buf = 0x10;
        cb.aio_nbytes = 8;
        cb.aio_offset = (int64_t)expected_len;
        submitted = syscall(SYS_io_submit, ctx, 1, requests);
        CHECK(submitted == 1, "EOF read with bad destination still submits");
        if (submitted == 1) {
            struct io_event event = {0};
            struct timespec timeout = {1, 0};
            CHECK_RET(syscall(SYS_io_getevents, ctx, 1, 1, &event, &timeout), 1,
                      "EOF read completes");
            CHECK(event.res == 0 && event.res2 == 0,
                  "EOF zero delivery completes with 0");
        }
        /* A zero-length request completes with 0 even against a bad
         * destination (probe Z4). */
        memset(&cb, 0, sizeof(cb));
        cb.aio_data = 0x77dd;
        cb.aio_lio_opcode = 0; /* IOCB_CMD_PREAD */
        cb.aio_fildes = (uint32_t)fd;
        cb.aio_buf = 0x10;
        cb.aio_nbytes = 0;
        submitted = syscall(SYS_io_submit, ctx, 1, requests);
        CHECK(submitted == 1, "zero-length read with bad destination submits");
        if (submitted == 1) {
            struct io_event event = {0};
            struct timespec timeout = {1, 0};
            CHECK_RET(syscall(SYS_io_getevents, ctx, 1, 1, &event, &timeout), 1,
                      "zero-length read completes");
            CHECK(event.res == 0 && event.res2 == 0,
                  "zero-length read completes with 0");
        }
        CHECK_RET(syscall(SYS_io_destroy, ctx), 0, "retire zero-delivery context");
    }
    close(fd);
}

int main(void)
{
    TEST_START("io_pgetevents syscall semantics");
    test_aio_read_completion_after_fd_close();
    test_aio_torn_read_short_counts();
    test_aio_import_clamps_huge_nbytes();
    test_aio_import_rejects_kernel_range_at_submit();
    test_aio_zero_delivery_is_efault();

    aio_context_t ctx = 0;
    CHECK_RET(syscall(SYS_io_setup, 4, &ctx), 0,
              "create context for io_pgetevents");

    if (ctx != 0) {
        struct io_event event;
        memset(&event, 0, sizeof(event));
        struct timespec zero_timeout = {0, 0};
        CHECK_RET(syscall(SYS_io_pgetevents, ctx, 0, 1, &event, NULL, 0), 0,
                  "io_pgetevents returns 0 when no completions are queued");
        CHECK_RET(syscall(SYS_io_pgetevents, ctx, 1, 1, &event, &zero_timeout, 0), 0,
                  "io_pgetevents honors zero timeout when min_nr waits");
        CHECK_RET(syscall(SYS_io_pgetevents, ctx, 0, 0, NULL, NULL, 0), 0,
                  "io_pgetevents with nr 0 returns 0");
        CHECK_ERR(syscall(SYS_io_pgetevents, ctx, 2, 1, &event, NULL, 0), EINVAL,
                  "io_pgetevents rejects min_nr greater than nr");
        CHECK_ERR(syscall(SYS_io_pgetevents, ctx, (long)-1, 1, &event, NULL, 0), EINVAL,
                  "io_pgetevents rejects negative min_nr");

        struct iocb cb;
        memset(&cb, 0, sizeof(cb));
        cb.aio_data = 0x3333;
        cb.aio_lio_opcode = IOCB_CMD_NOOP;
        struct iocb *list[1] = {&cb};

        CHECK_RET(syscall(SYS_io_submit, ctx, 1, list), 1,
                  "queue one noop completion for io_pgetevents");
        memset(&event, 0, sizeof(event));
        CHECK_RET(syscall(SYS_io_pgetevents, ctx, 1, 1, &event, NULL, 0), 1,
                  "io_pgetevents returns queued completion");
        CHECK(event.data == 0x3333, "io_pgetevents preserves completion data");
        CHECK(event.obj == (uint64_t)(uintptr_t)&cb,
              "io_pgetevents preserves iocb pointer");
        CHECK(event.res == 0 && event.res2 == 0,
              "io_pgetevents reports noop success");

        sigset_t mask;
        sigemptyset(&mask);
        sigaddset(&mask, SIGUSR1);
        struct aio_sigset_arg sigarg = {
            .sigmask = &mask,
            .sigsetsize = KERNEL_SIGSET_SIZE,
        };
        memset(&event, 0, sizeof(event));
        CHECK_RET(syscall(SYS_io_pgetevents, ctx, 0, 1, &event, &zero_timeout, &sigarg), 0,
                  "io_pgetevents accepts a valid raw sigmask wrapper");

        sigarg.sigmask = NULL;
        sigarg.sigsetsize = KERNEL_SIGSET_SIZE;
        CHECK_RET(syscall(SYS_io_pgetevents, ctx, 0, 1, &event, &zero_timeout, &sigarg), 0,
                  "io_pgetevents accepts wrapper with NULL inner sigmask");

        sigarg.sigmask = &mask;
        sigarg.sigsetsize = KERNEL_SIGSET_SIZE - 1;
        CHECK_ERR(syscall(SYS_io_pgetevents, ctx, 0, 1, &event, &zero_timeout, &sigarg), EINVAL,
                  "io_pgetevents rejects invalid sigsetsize");
        CHECK_ERR(syscall(SYS_io_pgetevents, ctx, 0, 1, &event, &zero_timeout,
                          (void *)(uintptr_t)1),
                  EFAULT,
                  "io_pgetevents rejects invalid sigmask wrapper pointer");

        CHECK_RET(syscall(SYS_io_destroy, ctx), 0,
                  "destroy io_pgetevents context");
    }

    CHECK_ERR(syscall(SYS_io_pgetevents, 0, 0, 1, NULL, NULL, 0), EINVAL,
              "io_pgetevents rejects invalid context");
    TEST_DONE();
}
