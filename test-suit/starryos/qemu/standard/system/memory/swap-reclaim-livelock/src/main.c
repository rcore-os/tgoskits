#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef TMPFS_MAGIC
#define TMPFS_MAGIC 0x01021994
#endif

#ifndef MADV_PAGEOUT
#define MADV_PAGEOUT 21
#endif

#define PAGE_SIZE 4096
#define PRESSURE_FILE "/tmp/bugfix-swap-reclaim-livelock.bin"
#define MIXED_FILE "/tmp/bugfix-swap-reclaim-mixed.bin"

static int g_pass = 0;
static int g_fail = 0;

static void cleanup_pressure_file(void) {
    unlink(PRESSURE_FILE);
    unlink(MIXED_FILE);
}

#define CHECK(cond, msg) do {                                           \
    if (cond) {                                                         \
        printf("  PASS | %s:%d | %s\n", __FILE__, __LINE__, (msg));     \
        g_pass++;                                                       \
    } else {                                                            \
        printf("  FAIL | %s:%d | %s | errno=%d (%s)\n",                 \
               __FILE__, __LINE__, (msg), errno, strerror(errno));      \
        g_fail++;                                                       \
    }                                                                   \
} while (0)

static int read_meminfo_kb(const char *key, uint64_t *out_kb) {
    FILE *fp = fopen("/proc/meminfo", "r");
    if (!fp) return -1;
    char line[256];
    size_t key_len = strlen(key);
    int found = -1;
    while (fgets(line, sizeof(line), fp)) {
        if (strncmp(line, key, key_len) == 0) {
            unsigned long long val = 0;
            if (sscanf(line + key_len, "%llu", &val) == 1) {
                *out_kb = (uint64_t)val;
                found = 0;
                break;
            }
        }
    }
    fclose(fp);
    return found;
}

static int exercise_multi_page_work(void) {
    /* Exercise simultaneous multi-page accesses (copy across distinct pages),
     * unaligned multi-page stdout writes, and fork/waitpid under low memory. */
    const size_t pages = 16;
    const size_t len = pages * PAGE_SIZE;
    unsigned char *src = mmap(NULL, len, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char *dst = mmap(NULL, len, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (src == MAP_FAILED || dst == MAP_FAILED) {
        if (src != MAP_FAILED) munmap(src, len);
        if (dst != MAP_FAILED) munmap(dst, len);
        return -1;
    }

    for (size_t round = 0; round < 8; round++) {
        for (size_t p = 0; p < pages; p++) {
            unsigned char tag = (unsigned char)((round * 31 + p * 7 + 1) & 0xff);
            memset(src + p * PAGE_SIZE, tag, PAGE_SIZE);
        }
        /* Cross-page memcpy forces source and destination pages resident together. */
        for (size_t p = 0; p < pages; p++) {
            size_t q = pages - 1 - p;
            memcpy(dst + q * PAGE_SIZE, src + p * PAGE_SIZE, PAGE_SIZE);
        }
        for (size_t p = 0; p < pages; p++) {
            size_t q = pages - 1 - p;
            unsigned char tag = (unsigned char)((round * 31 + p * 7 + 1) & 0xff);
            if (dst[q * PAGE_SIZE] != tag || dst[q * PAGE_SIZE + PAGE_SIZE - 1] != tag) {
                munmap(src, len);
                munmap(dst, len);
                return -2;
            }
        }
    }

    /* Interleave >32 file-backed faults with anonymous working-set accesses
     * so any file-backed pollution of the recent-fault window is exposed. */
    const size_t file_pages = 48;
    const size_t file_len = file_pages * PAGE_SIZE;
    int mfd = open(MIXED_FILE, O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (mfd < 0) {
        munmap(src, len);
        munmap(dst, len);
        return -8;
    }
    unsigned char fpage[PAGE_SIZE];
    memset(fpage, 0x6b, sizeof(fpage));
    for (size_t p = 0; p < file_pages; p++) {
        if (write(mfd, fpage, sizeof(fpage)) != (ssize_t)sizeof(fpage)) {
            close(mfd);
            munmap(src, len);
            munmap(dst, len);
            return -9;
        }
    }
    unsigned char *fm = mmap(NULL, file_len, PROT_READ | PROT_WRITE, MAP_PRIVATE, mfd, 0);
    close(mfd);
    if (fm == MAP_FAILED) {
        munmap(src, len);
        munmap(dst, len);
        return -10;
    }
    volatile unsigned char acc = 0;
    for (size_t p = 0; p < file_pages; p++) {
        acc ^= fm[p * PAGE_SIZE];
        if ((p & 3) == 0) {
            fm[p * PAGE_SIZE] = (unsigned char)(0x80 + (p & 0x3f));
        }
        /* Re-touch anonymous pair after file-backed faults. */
        size_t a = p % pages;
        size_t b = pages - 1 - a;
        dst[b * PAGE_SIZE + 17] = src[a * PAGE_SIZE + 17];
    }
    (void)acc;
    munmap(fm, file_len);
    unlink(MIXED_FILE);

    /* Multi-page unaligned write to a pipe to exercise copy_from_user across pages. */
    int pfd[2];
    if (pipe(pfd) != 0) {
        munmap(src, len);
        munmap(dst, len);
        return -3;
    }
    const size_t chunk = 3 * PAGE_SIZE + 517;
    ssize_t w = write(pfd[1], dst + 333, chunk);
    ssize_t r = 0;
    unsigned char *rbuf = malloc(chunk);
    if (!rbuf) {
        close(pfd[0]);
        close(pfd[1]);
        munmap(src, len);
        munmap(dst, len);
        return -4;
    }
    while ((size_t)r < chunk) {
        ssize_t n = read(pfd[0], rbuf + r, chunk - (size_t)r);
        if (n <= 0) break;
        r += n;
    }
    int pipe_ok = (w == (ssize_t)chunk && r == (ssize_t)chunk &&
                   memcmp(rbuf, dst + 333, chunk) == 0);
    free(rbuf);
    close(pfd[0]);
    close(pfd[1]);
    munmap(src, len);
    munmap(dst, len);
    if (!pipe_ok) return -5;

    /* Child process fault + formatted output + exit under low memory. */
    fflush(stdout);
    pid_t pid = fork();
    if (pid < 0) return -6;
    if (pid == 0) {
        size_t clen = 8 * PAGE_SIZE;
        unsigned char *cmem = mmap(NULL, clen, PROT_READ | PROT_WRITE,
                                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (cmem == MAP_FAILED) _exit(10);
        for (size_t p = 0; p < 8; p++) {
            memset(cmem + p * PAGE_SIZE, (int)(0x40 + p), PAGE_SIZE);
        }
        for (size_t p = 0; p < 8; p++) {
            if (cmem[p * PAGE_SIZE] != (unsigned char)(0x40 + p)) _exit(11);
        }
        printf("  child forward progress ok (pid=%d)\n", (int)getpid());
        fflush(stdout);
        munmap(cmem, clen);
        _exit(0);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        return -7;
    }
    return 0;
}

static void case1_low_memory_tmpfs_no_livelock(void) {
    printf("[case1] low-memory tmpfs pressure does not livelock page faults\n");
    uint64_t total_kb = 0, free_kb = 0;
    CHECK(read_meminfo_kb("MemTotal:", &total_kb) == 0 && total_kb > 0,
          "read MemTotal from /proc/meminfo");
    CHECK(read_meminfo_kb("MemFree:", &free_kb) == 0,
          "read MemFree from /proc/meminfo");

    struct statfs sfs;
    int tmp_is_tmpfs = (statfs("/tmp", &sfs) == 0 && (uint64_t)sfs.f_type == TMPFS_MAGIC);

    /* Push MemFree below MemTotal/8 (direct-reclaim threshold) on bounded-RAM
     * QEMU guests (<= 4 GiB) where /tmp is RAM-backed tmpfs. Leave ~10% free
     * headroom so the test triggers both background (1/4) and direct (1/8)
     * reclaim without exhausting physical RAM. */
    int applied_pressure = 0;
    if (tmp_is_tmpfs && total_kb <= 4ULL * 1024ULL * 1024ULL) {
        uint64_t target_free_kb = total_kb / 10;
        if (target_free_kb < 32ULL * 1024ULL) {
            target_free_kb = 32ULL * 1024ULL;
        }
        int fd = open(PRESSURE_FILE, O_CREAT | O_RDWR | O_TRUNC, 0600);
        CHECK(fd >= 0, "open /tmp pressure file");
        if (fd >= 0) {
            const size_t blk = 4 * 1024 * 1024;
            unsigned char *zeros = calloc(1, blk);
            CHECK(zeros != NULL, "allocate 4 MiB zero block");
            if (zeros) {
                uint64_t cur_free_kb = free_kb;
                size_t written_mb = 0;
                while (cur_free_kb > target_free_kb) {
                    uint64_t delta_kb = cur_free_kb - target_free_kb;
                    size_t step = (delta_kb * 1024ULL > blk) ? blk : (size_t)(delta_kb * 1024ULL);
                    step &= ~(PAGE_SIZE - 1);
                    if (step == 0) break;
                    ssize_t n = write(fd, zeros, step);
                    if (n <= 0) break;
                    written_mb += (size_t)n / (1024 * 1024);
                    if (read_meminfo_kb("MemFree:", &cur_free_kb) != 0) break;
                }
                free(zeros);
                printf("  filled /tmp by %zu MiB: MemTotal=%llu MiB MemFree=%llu MiB (1/8=%llu MiB)\n",
                       written_mb,
                       (unsigned long long)(total_kb / 1024),
                       (unsigned long long)(cur_free_kb / 1024),
                       (unsigned long long)(total_kb / 8 / 1024));
                fflush(stdout);
                applied_pressure = (cur_free_kb < total_kb / 8);
                CHECK(applied_pressure, "MemFree dropped below MemTotal/8 direct-reclaim threshold");
            }
            close(fd);
        }
    } else {
        printf("  skipping /tmp RAM fill on large/non-tmpfs host (MemTotal=%llu MiB, tmpfs=%d)\n",
               (unsigned long long)(total_kb / 1024), tmp_is_tmpfs);
    }

    int rc = exercise_multi_page_work();
    cleanup_pressure_file();
    CHECK(rc == 0, "multi-page faults, copy_from_user, and fork complete without livelock");
}

static void case2_explicit_pageout_and_refault(void) {
    printf("[case2] explicit MADV_PAGEOUT still evicts and restores pages\n");
    const size_t pages = 32;
    const size_t len = pages * PAGE_SIZE;
    unsigned char *buf = mmap(NULL, len, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(buf != MAP_FAILED, "mmap 32 anonymous pages");
    if (buf == MAP_FAILED) return;

    for (size_t p = 0; p < pages; p++) {
        memset(buf + p * PAGE_SIZE, (int)(0x50 + p), PAGE_SIZE);
    }
    int prc = (int)syscall(SYS_madvise, buf, len, MADV_PAGEOUT);
    CHECK(prc == 0, "madvise(MADV_PAGEOUT) succeeds");

    int intact = 1;
    for (size_t p = 0; p < pages; p++) {
        unsigned char expected = (unsigned char)(0x50 + p);
        if (buf[p * PAGE_SIZE] != expected || buf[p * PAGE_SIZE + PAGE_SIZE - 1] != expected) {
            intact = 0;
            break;
        }
    }
    CHECK(intact, "all 32 pages restored intact after MADV_PAGEOUT");
    munmap(buf, len);
}

int main(void) {
    atexit(cleanup_pressure_file);
    alarm(30);
    case1_low_memory_tmpfs_no_livelock();
    case2_explicit_pageout_and_refault();
    printf("SUMMARY: pass=%d fail=%d\n", g_pass, g_fail);
    return g_fail == 0 ? 0 : 1;
}
