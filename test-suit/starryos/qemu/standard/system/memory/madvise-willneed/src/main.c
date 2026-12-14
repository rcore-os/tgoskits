#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef MADV_PAGEOUT
#define MADV_PAGEOUT 21
#endif

static size_t page;

static void require(int condition, const char *operation)
{
    if (!condition) {
        int saved_errno = errno;
        fprintf(stderr, "MADVISE_WILLNEED_FAILED: %s (errno=%d: %s)\n",
                operation, saved_errno, strerror(saved_errno));
        exit(1);
    }
}

static int is_resident(void *addr)
{
    unsigned char vec = 0;
    require(syscall(SYS_mincore, addr, page, &vec) == 0, "mincore");
    return (vec & 1) != 0;
}

static int wait_resident(void *addr)
{
    for (int attempt = 0; attempt < 50; ++attempt) {
        if (is_resident(addr)) {
            return 1;
        }
        usleep(10000);
    }
    return is_resident(addr);
}

static void expect_bytes(const volatile unsigned char *p, size_t len, unsigned char expected)
{
    for (size_t i = 0; i < len; ++i) {
        if (p[i] != expected) {
            fprintf(stderr, "byte mismatch at %zu: expected 0x%02x got 0x%02x\n",
                    i, expected, p[i]);
            exit(1);
        }
    }
}

static void evict_file_cache(int fd, size_t pages)
{
    size_t len = pages * page;
    void *shared = mmap(NULL, len, PROT_READ, MAP_SHARED, fd, 0);
    require(shared != MAP_FAILED, "mmap shared for cache eviction");
    require(syscall(SYS_madvise, shared, len, MADV_PAGEOUT) == 0,
            "madvise(MADV_PAGEOUT) on shared file");
    (void)posix_fadvise(fd, 0, (off_t)len, POSIX_FADV_DONTNEED);
    for (size_t i = 0; i < pages; ++i) {
        require(!is_resident((unsigned char *)shared + i * page),
                "file page evicted before MADV_WILLNEED");
    }
    require(munmap(shared, len) == 0, "munmap eviction helper");
}

static int create_disk_file(size_t pages)
{
    int fd = -1;
    char root_path[] = "/root/madvise-willneed-XXXXXX";
    char tmp_path[] = "/tmp/madvise-willneed-XXXXXX";
    if (geteuid() == 0) {
        fd = mkstemp(root_path);
        if (fd >= 0) {
            require(unlink(root_path) == 0, "unlink /root test file");
        }
    }
    if (fd < 0) {
        fd = mkstemp(tmp_path);
        require(fd >= 0, "create test file");
        require(unlink(tmp_path) == 0, "unlink /tmp test file");
    }

    unsigned char *buf = malloc(page);
    require(buf != NULL, "allocate page buffer");
    for (size_t i = 0; i < pages; ++i) {
        memset(buf, (unsigned char)(0x40 + i), page);
        require(pwrite(fd, buf, page, (off_t)(i * page)) == (ssize_t)page,
                "pwrite test page");
    }
    free(buf);
    require(fsync(fd) == 0, "fsync disk test file");
    return fd;
}

static void test_private_file_prefetch_and_eof(int fd)
{
    evict_file_cache(fd, 4);

    // Map 5 pages of a 4-page file: pages 0..3 are file-backed, page 4 is past EOF.
    unsigned char *priv = mmap(NULL, 5 * page, PROT_READ, MAP_PRIVATE, fd, 0);
    require(priv != MAP_FAILED, "mmap MAP_PRIVATE file");
    for (size_t i = 0; i < 5; ++i) {
        require(!is_resident(priv + i * page), "private file nonresident before willneed");
    }

    require(syscall(SYS_madvise, priv, 5 * page, MADV_WILLNEED) == 0,
            "madvise(MADV_WILLNEED) on MAP_PRIVATE file including past-EOF tail");
    for (size_t i = 0; i < 4; ++i) {
        require(wait_resident(priv + i * page),
                "MAP_PRIVATE file page prefetched into page cache");
    }
    require(!is_resident(priv + 4 * page), "past-EOF page remains nonresident");

    for (size_t i = 0; i < 4; ++i) {
        expect_bytes(priv + i * page, page, (unsigned char)(0x40 + i));
    }

    // Exercise the POSIX wrapper used by real workloads such as llama.cpp.
    require(posix_madvise(priv, 4 * page, POSIX_MADV_WILLNEED) == 0,
            "posix_madvise(POSIX_MADV_WILLNEED) on MAP_PRIVATE file");

    require(munmap(priv, 5 * page) == 0, "munmap private file");
}

static void test_private_file_offset_and_prot_none(int fd)
{
    evict_file_cache(fd, 4);

    unsigned char *priv = mmap(NULL, 2 * page, PROT_NONE, MAP_PRIVATE, fd, (off_t)page);
    require(priv != MAP_FAILED, "mmap PROT_NONE MAP_PRIVATE file at page offset 1");

    // Unlike MADV_POPULATE_READ, MADV_WILLNEED succeeds on PROT_NONE file mappings.
    require(syscall(SYS_madvise, priv, 2 * page, MADV_WILLNEED) == 0,
            "madvise(MADV_WILLNEED) on PROT_NONE private file");
    require(wait_resident(priv), "offset page 1 prefetched under PROT_NONE");
    require(wait_resident(priv + page), "offset page 2 prefetched under PROT_NONE");

    require(mprotect(priv, 2 * page, PROT_READ) == 0, "mprotect PROT_NONE -> PROT_READ");
    expect_bytes(priv, page, 0x41);
    expect_bytes(priv + page, page, 0x42);
    require(munmap(priv, 2 * page) == 0, "munmap PROT_NONE private file");
}

static void test_shared_file_prefetch(int fd)
{
    evict_file_cache(fd, 4);

    unsigned char *shared = mmap(NULL, 4 * page, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    require(shared != MAP_FAILED, "mmap MAP_SHARED file");
    for (size_t i = 0; i < 4; ++i) {
        require(!is_resident(shared + i * page), "shared file nonresident before willneed");
    }

    require(syscall(SYS_madvise, shared, 4 * page, MADV_WILLNEED) == 0,
            "madvise(MADV_WILLNEED) on MAP_SHARED file");
    for (size_t i = 0; i < 4; ++i) {
        require(wait_resident(shared + i * page),
                "MAP_SHARED file page prefetched into page cache");
    }
    for (size_t i = 0; i < 4; ++i) {
        expect_bytes(shared + i * page, page, (unsigned char)(0x40 + i));
    }

    require(munmap(shared, 4 * page) == 0, "munmap shared file");
}

static void test_hole_prefetches_mapped_fragments_and_returns_enomem(int fd)
{
    evict_file_cache(fd, 4);

    unsigned char *base = mmap(NULL, 4 * page, PROT_READ, MAP_PRIVATE, fd, 0);
    require(base != MAP_FAILED, "mmap 4 pages for hole test");
    require(munmap(base + page, page) == 0, "create hole at page 1");

    errno = 0;
    require(syscall(SYS_madvise, base, 4 * page, MADV_WILLNEED) == -1 && errno == ENOMEM,
            "madvise(MADV_WILLNEED) with hole returns ENOMEM");
    require(wait_resident(base), "mapped prefix page 0 prefetched despite hole");
    require(wait_resident(base + 2 * page), "mapped suffix page 2 prefetched despite hole");
    require(wait_resident(base + 3 * page), "mapped suffix page 3 prefetched despite hole");

    require(munmap(base, page) == 0, "munmap prefix");
    require(munmap(base + 2 * page, 2 * page) == 0, "munmap suffix");
}

static void test_shared_anon_and_memfd(void)
{
    unsigned char *sa = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                             MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    require(sa != MAP_FAILED, "mmap MAP_SHARED | MAP_ANONYMOUS");
    require(syscall(SYS_madvise, sa, 2 * page, MADV_WILLNEED) == 0,
            "madvise(MADV_WILLNEED) on MAP_SHARED | MAP_ANONYMOUS");
    require(!is_resident(sa) && !is_resident(sa + page),
            "untouched shared anonymous pages stay nonresident");
    require(munmap(sa, 2 * page) == 0, "munmap shared anonymous");

    int mfd = (int)syscall(SYS_memfd_create, "willneed-memfd", 0);
    require(mfd >= 0, "memfd_create");
    require(ftruncate(mfd, (off_t)(2 * page)) == 0, "ftruncate memfd");
    unsigned char byte = 0x77;
    require(pwrite(mfd, &byte, 1, 0) == 1, "write memfd page 0");

    unsigned char *mf_shared = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    require(mf_shared != MAP_FAILED, "mmap shared memfd");
    require(syscall(SYS_madvise, mf_shared, 2 * page, MADV_WILLNEED) == 0,
            "madvise(MADV_WILLNEED) on shared memfd");
    require(mf_shared[0] == 0x77, "shared memfd byte preserved");
    require(munmap(mf_shared, 2 * page) == 0, "munmap shared memfd");

    unsigned char *mf_priv = mmap(NULL, 2 * page, PROT_READ, MAP_PRIVATE, mfd, 0);
    require(mf_priv != MAP_FAILED, "mmap private memfd");
    require(syscall(SYS_madvise, mf_priv, 2 * page, MADV_WILLNEED) == 0,
            "madvise(MADV_WILLNEED) on private memfd");
    require(mf_priv[0] == 0x77, "private memfd byte preserved");
    require(munmap(mf_priv, 2 * page) == 0, "munmap private memfd");
    require(close(mfd) == 0, "close memfd");
}

static void test_mixed_file_and_anon_span_and_validation(int fd)
{
    evict_file_cache(fd, 4);

    // Reserve a contiguous 2-page window: page 0 = private file, page 1 = private anon.
    unsigned char *window = mmap(NULL, 2 * page, PROT_NONE,
                                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(window != MAP_FAILED, "reserve mixed window");
    require(mmap(window, page, PROT_READ, MAP_PRIVATE | MAP_FIXED, fd, 0) == window,
            "map private file into mixed page 0");
    require(mmap(window + page, page, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == window + page,
            "map private anon into mixed page 1");

    memset(window + page, 0x9b, page);
    require(syscall(SYS_madvise, window + page, page, MADV_PAGEOUT) == 0,
            "pageout mixed private anon page 1");
    require(!is_resident(window), "mixed file page 0 nonresident before willneed");

    require(syscall(SYS_madvise, window, 2 * page, MADV_WILLNEED) == 0,
            "madvise(MADV_WILLNEED) across mixed private-file + private-anon VMAs");
    require(wait_resident(window), "mixed file page 0 prefetched");
    expect_bytes(window, page, 0x40);
    expect_bytes(window + page, page, 0x9b);

    // Alignment and zero-length validation.
    errno = 0;
    require(syscall(SYS_madvise, window + 1, 0, MADV_WILLNEED) == -1 && errno == EINVAL,
            "unaligned zero-length MADV_WILLNEED returns EINVAL");
    require(syscall(SYS_madvise, window, 0, MADV_WILLNEED) == 0,
            "aligned zero-length MADV_WILLNEED succeeds");

    require(munmap(window, 2 * page) == 0, "munmap mixed window");
}

int main(void)
{
    long ps = sysconf(_SC_PAGESIZE);
    require(ps > 0, "sysconf(_SC_PAGESIZE)");
    page = (size_t)ps;

    int fd = create_disk_file(4);
    test_private_file_prefetch_and_eof(fd);
    test_private_file_offset_and_prot_none(fd);
    test_shared_file_prefetch(fd);
    test_hole_prefetches_mapped_fragments_and_returns_enomem(fd);
    test_shared_anon_and_memfd();
    test_mixed_file_and_anon_span_and_validation(fd);
    require(close(fd) == 0, "close disk test file");

    puts("MADVISE_WILLNEED_PASSED");
    return 0;
}
