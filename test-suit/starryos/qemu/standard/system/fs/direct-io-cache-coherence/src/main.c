#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define PAGE_SIZE_BYTES 4096U
#define INITIAL_PAGES   16U
#define INITIAL_SIZE    (INITIAL_PAGES * PAGE_SIZE_BYTES)
#define TRUNCATED_SIZE  (2U * PAGE_SIZE_BYTES)

static int fails = 0;

static void fill_pattern(uint8_t *buf, size_t len, uint8_t tag, size_t base_offset)
{
    for (size_t i = 0; i < len; i++) {
        size_t pos = base_offset + i;
        buf[i] = (uint8_t)(tag ^ (pos & 0xffU) ^ ((pos >> 8) * 13U) ^ ((pos >> 12) * 37U));
    }
}

static int verify_pattern(const uint8_t *buf, size_t len, uint8_t tag, size_t base_offset,
                          const char *label)
{
    for (size_t i = 0; i < len; i++) {
        size_t pos = base_offset + i;
        uint8_t exp = (uint8_t)(tag ^ (pos & 0xffU) ^ ((pos >> 8) * 13U) ^ ((pos >> 12) * 37U));
        if (buf[i] != exp) {
            printf("  FAIL: %s mismatch at rel+0x%zx (file+0x%zx): got 0x%02x expected 0x%02x\n",
                   label, i, pos, buf[i], exp);
            fails++;
            return -1;
        }
    }
    printf("  PASS: %s\n", label);
    return 0;
}

static int pwrite_all(int fd, const void *buf, size_t len, off_t offset)
{
    const uint8_t *p = (const uint8_t *)buf;
    size_t done = 0;
    while (done < len) {
        ssize_t n = pwrite(fd, p + done, len - done, offset + (off_t)done);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (n == 0) {
            errno = EIO;
            return -1;
        }
        done += (size_t)n;
    }
    return 0;
}

static int write_all(int fd, const void *buf, size_t len)
{
    const uint8_t *p = (const uint8_t *)buf;
    size_t done = 0;
    while (done < len) {
        ssize_t n = write(fd, p + done, len - done);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (n == 0) {
            errno = EIO;
            return -1;
        }
        done += (size_t)n;
    }
    return 0;
}

static int pread_all(int fd, void *buf, size_t len, off_t offset)
{
    uint8_t *p = (uint8_t *)buf;
    size_t done = 0;
    while (done < len) {
        ssize_t n = pread(fd, p + done, len - done, offset + (off_t)done);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (n == 0)
            break;
        done += (size_t)n;
    }
    return done == len ? 0 : -1;
}

int main(int argc, char **argv)
{
    const char *dir = (argc > 1 && argv[1][0] != '\0') ? argv[1] : "/root";
    char path[256];
    snprintf(path, sizeof(path), "%s/direct-io-cache-coherence-%ld.bin", dir, (long)getpid());
    unlink(path);

    printf("TEST direct-io-cache-coherence path=%s\n", path);

    void *raw_w = NULL;
    void *raw_r = NULL;
    void *raw_small = NULL;
    if (posix_memalign(&raw_w, PAGE_SIZE_BYTES, INITIAL_SIZE) != 0 ||
        posix_memalign(&raw_r, PAGE_SIZE_BYTES, INITIAL_SIZE) != 0 ||
        posix_memalign(&raw_small, PAGE_SIZE_BYTES, PAGE_SIZE_BYTES) != 0) {
        printf("  FAIL: posix_memalign failed\n");
        return 1;
    }
    uint8_t *wbuf = (uint8_t *)raw_w;
    uint8_t *rbuf = (uint8_t *)raw_r;
    uint8_t *sbuf = (uint8_t *)raw_small;

    int buf_fd = -1;
    int dio_ro_fd = -1;
    int dio_wo_fd = -1;
    int dio_app_fd = -1;

    buf_fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (buf_fd < 0) {
        printf("  FAIL: open buffered rw failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }

    /* 1. Buffered write growing a new 64 KiB file (NO fsync) -> O_RDONLY|O_DIRECT read */
    fill_pattern(wbuf, INITIAL_SIZE, 0xA1U, 0);
    if (pwrite_all(buf_fd, wbuf, INITIAL_SIZE, 0) != 0) {
        printf("  FAIL: buffered initial pwrite failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }

    dio_ro_fd = open(path, O_RDONLY | O_DIRECT);
    if (dio_ro_fd < 0) {
        printf("  FAIL: open O_RDONLY|O_DIRECT failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    memset(rbuf, 0x55, INITIAL_SIZE);
    if (pread_all(dio_ro_fd, rbuf, INITIAL_SIZE, 0) != 0) {
        printf("  FAIL: O_DIRECT initial pread failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    verify_pattern(rbuf, INITIAL_SIZE, 0xA1U, 0, "1. O_DIRECT read sees buffered growing writes without fsync");

    /* 2. Buffered overwrite of page 1 (NO fsync) -> O_DIRECT read observes updated page 1 + original pages 0 & 2 */
    fill_pattern(sbuf, PAGE_SIZE_BYTES, 0xB2U, PAGE_SIZE_BYTES);
    if (pwrite_all(buf_fd, sbuf, PAGE_SIZE_BYTES, PAGE_SIZE_BYTES) != 0) {
        printf("  FAIL: buffered overwrite page 1 failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    memset(rbuf, 0x55, 3U * PAGE_SIZE_BYTES);
    if (pread_all(dio_ro_fd, rbuf, 3U * PAGE_SIZE_BYTES, 0) != 0) {
        printf("  FAIL: O_DIRECT pread pages 0..2 failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    verify_pattern(rbuf, PAGE_SIZE_BYTES, 0xA1U, 0, "2a. page 0 unchanged on O_DIRECT read");
    verify_pattern(rbuf + PAGE_SIZE_BYTES, PAGE_SIZE_BYTES, 0xB2U, PAGE_SIZE_BYTES,
                   "2b. O_DIRECT read sees buffered overwrite on page 1 without fsync");
    verify_pattern(rbuf + 2U * PAGE_SIZE_BYTES, PAGE_SIZE_BYTES, 0xA1U, 2U * PAGE_SIZE_BYTES,
                   "2c. page 2 unchanged on O_DIRECT read");

    /* Ensure page 2 is resident in buffered cache before O_DIRECT overwrites it. */
    memset(rbuf, 0, PAGE_SIZE_BYTES);
    if (pread_all(buf_fd, rbuf, PAGE_SIZE_BYTES, 2U * PAGE_SIZE_BYTES) != 0 ||
        verify_pattern(rbuf, PAGE_SIZE_BYTES, 0xA1U, 2U * PAGE_SIZE_BYTES, "warm page 2 in buffered cache") != 0) {
        goto out;
    }

    /* 3. O_WRONLY|O_DIRECT overwrite of page 2 -> buffered read on already-open warm buffered fd */
    dio_wo_fd = open(path, O_WRONLY | O_DIRECT);
    if (dio_wo_fd < 0) {
        printf("  FAIL: open O_WRONLY|O_DIRECT failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    fill_pattern(sbuf, PAGE_SIZE_BYTES, 0xC3U, 2U * PAGE_SIZE_BYTES);
    if (pwrite_all(dio_wo_fd, sbuf, PAGE_SIZE_BYTES, 2U * PAGE_SIZE_BYTES) != 0) {
        printf("  FAIL: O_DIRECT pwrite page 2 failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    memset(rbuf, 0x55, PAGE_SIZE_BYTES);
    if (pread_all(buf_fd, rbuf, PAGE_SIZE_BYTES, 2U * PAGE_SIZE_BYTES) != 0) {
        printf("  FAIL: buffered pread page 2 after O_DIRECT overwrite failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    verify_pattern(rbuf, PAGE_SIZE_BYTES, 0xC3U, 2U * PAGE_SIZE_BYTES,
                   "3. warm buffered fd sees O_DIRECT overwrite on page 2");

    /* 4. O_WRONLY|O_APPEND|O_DIRECT append of 4096 bytes -> buffered fstat & pread */
    dio_app_fd = open(path, O_WRONLY | O_APPEND | O_DIRECT);
    if (dio_app_fd < 0) {
        printf("  FAIL: open O_WRONLY|O_APPEND|O_DIRECT failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    fill_pattern(sbuf, PAGE_SIZE_BYTES, 0xD4U, INITIAL_SIZE);
    if (write_all(dio_app_fd, sbuf, PAGE_SIZE_BYTES) != 0) {
        printf("  FAIL: O_APPEND|O_DIRECT write failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    struct stat st;
    if (fstat(buf_fd, &st) != 0) {
        printf("  FAIL: buffered fstat after O_APPEND|O_DIRECT failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
        goto out;
    }
    if (st.st_size != (off_t)(INITIAL_SIZE + PAGE_SIZE_BYTES)) {
        printf("  FAIL: buffered fstat size after O_APPEND|O_DIRECT got %lld expected %u\n",
               (long long)st.st_size, INITIAL_SIZE + PAGE_SIZE_BYTES);
        fails++;
        goto out;
    }
    memset(rbuf, 0x55, PAGE_SIZE_BYTES);
    if (pread_all(buf_fd, rbuf, PAGE_SIZE_BYTES, INITIAL_SIZE) != 0) {
        printf("  FAIL: buffered pread of O_APPEND|O_DIRECT tail failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    verify_pattern(rbuf, PAGE_SIZE_BYTES, 0xD4U, INITIAL_SIZE,
                   "4. buffered fstat & pread observe O_APPEND|O_DIRECT tail");

    /* 5. O_WRONLY|O_DIRECT ftruncate(8192) -> buffered fstat & pread observes truncated size and EOF */
    if (ftruncate(dio_wo_fd, TRUNCATED_SIZE) != 0) {
        printf("  FAIL: ftruncate on O_DIRECT fd failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    if (fstat(buf_fd, &st) != 0) {
        printf("  FAIL: buffered fstat after O_DIRECT ftruncate failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
        goto out;
    }
    if (st.st_size != (off_t)TRUNCATED_SIZE) {
        printf("  FAIL: buffered fstat size after O_DIRECT ftruncate got %lld expected %u\n",
               (long long)st.st_size, TRUNCATED_SIZE);
        fails++;
        goto out;
    }
    ssize_t eof_n = pread(buf_fd, rbuf, PAGE_SIZE_BYTES, TRUNCATED_SIZE);
    if (eof_n != 0) {
        printf("  FAIL: buffered pread at truncated offset got %zd expected 0 (errno=%d: %s)\n",
               eof_n, errno, strerror(errno));
        fails++;
        goto out;
    }
    printf("  PASS: 5. buffered fstat & pread observe O_DIRECT ftruncate EOF\n");

    /* 6. MAP_SHARED (unpinned & mlock-pinned) page + O_DIRECT overwrite coherence */
    uint8_t *mapped = (uint8_t *)mmap(NULL, PAGE_SIZE_BYTES, PROT_READ | PROT_WRITE,
                                      MAP_SHARED, buf_fd, 0);
    if (mapped == MAP_FAILED) {
        printf("  FAIL: mmap MAP_SHARED failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
        goto out;
    }
    if (verify_pattern(mapped, PAGE_SIZE_BYTES, 0xA1U, 0,
                       "6a. initial MAP_SHARED view of page 0") != 0) {
        munmap(mapped, PAGE_SIZE_BYTES);
        goto out;
    }

    fill_pattern(sbuf, PAGE_SIZE_BYTES, 0xE5U, 0);
    if (pwrite_all(dio_wo_fd, sbuf, PAGE_SIZE_BYTES, 0) != 0) {
        printf("  FAIL: O_DIRECT overwrite of unpinned mapped page failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
        munmap(mapped, PAGE_SIZE_BYTES);
        goto out;
    }
    verify_pattern(mapped, PAGE_SIZE_BYTES, 0xE5U, 0,
                   "6b. unpinned MAP_SHARED observes O_DIRECT overwrite");
    if (pread_all(buf_fd, rbuf, PAGE_SIZE_BYTES, 0) != 0) {
        printf("  FAIL: buffered pread page 0 after 6b failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
        munmap(mapped, PAGE_SIZE_BYTES);
        goto out;
    }
    verify_pattern(rbuf, PAGE_SIZE_BYTES, 0xE5U, 0,
                   "6c. buffered pread matches unpinned MAP_SHARED");

    if (mlock(mapped, PAGE_SIZE_BYTES) != 0) {
        printf("  FAIL: mlock mapped page 0 failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
        munmap(mapped, PAGE_SIZE_BYTES);
        goto out;
    }
    fill_pattern(sbuf, PAGE_SIZE_BYTES, 0xF6U, 0);
    if (pwrite_all(dio_wo_fd, sbuf, PAGE_SIZE_BYTES, 0) != 0) {
        printf("  FAIL: O_DIRECT overwrite of mlock-pinned mapped page failed (errno=%d: %s)\n",
               errno, strerror(errno));
        fails++;
        munlock(mapped, PAGE_SIZE_BYTES);
        munmap(mapped, PAGE_SIZE_BYTES);
        goto out;
    }
    verify_pattern(mapped, PAGE_SIZE_BYTES, 0xF6U, 0,
                   "6d. mlock-pinned MAP_SHARED observes O_DIRECT overwrite");
    if (pread_all(buf_fd, rbuf, PAGE_SIZE_BYTES, 0) != 0 ||
        verify_pattern(rbuf, PAGE_SIZE_BYTES, 0xF6U, 0,
                       "6e. buffered pread observes pinned O_DIRECT overwrite") != 0) {
        munlock(mapped, PAGE_SIZE_BYTES);
        munmap(mapped, PAGE_SIZE_BYTES);
        goto out;
    }
    memset(rbuf, 0x55, PAGE_SIZE_BYTES);
    if (pread_all(dio_ro_fd, rbuf, PAGE_SIZE_BYTES, 0) != 0 ||
        verify_pattern(rbuf, PAGE_SIZE_BYTES, 0xF6U, 0,
                       "6f. O_DIRECT pread observes pinned O_DIRECT overwrite") != 0) {
        munlock(mapped, PAGE_SIZE_BYTES);
        munmap(mapped, PAGE_SIZE_BYTES);
        goto out;
    }
    if (munlock(mapped, PAGE_SIZE_BYTES) != 0) {
        printf("  FAIL: munlock failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
    }
    if (munmap(mapped, PAGE_SIZE_BYTES) != 0) {
        printf("  FAIL: munmap failed (errno=%d: %s)\n", errno, strerror(errno));
        fails++;
    }

out:
    if (dio_app_fd >= 0) close(dio_app_fd);
    if (dio_wo_fd >= 0) close(dio_wo_fd);
    if (dio_ro_fd >= 0) close(dio_ro_fd);
    if (buf_fd >= 0) close(buf_fd);
    unlink(path);
    free(raw_small);
    free(raw_r);
    free(raw_w);
    printf("RESULT direct-io-cache-coherence fails=%d\n", fails);
    return fails == 0 ? 0 : 1;
}
