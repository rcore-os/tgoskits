/*
 * bugfix-mmap-fault-writeback-race — Concurrent reproducer for Bug 1
 * (mm/aspace fault write-enable vs file writeback protection & stale rmap).
 *
 * Uses NVMe ext4 (/var/tmp) so fdatasync() and msync(MS_SYNC) drive real
 * FilePageDomain::protect_dirty_page -> AddrSpace::protect_mapping_slot
 * write-protection concurrently with multi-process MAP_SHARED page faults
 * and mmap(MAP_FIXED)/munmap slot teardown.
 *
 * Phase A: Fault write-enable vs fdatasync() race (catches Window 1/2:
 *          SIGBUS / NeedsRepair / EIO from BadState).
 * Phase B: Stale rmap snapshot vs mmap(MAP_FIXED)/munmap/fdatasync() race
 *          (catches Window 3: EIO from CacheMappingResult::Failed / BadState).
 *
 * Note on EBUSY: FilePageDomain::protect_dirty_page uses non-blocking
 * pin.try_lock() on peer address spaces to preserve lock order. Under
 * concurrent mmap/munmap/fault activity, fdatasync() may return EBUSY
 * (CacheMappingResult::Busy) transiently, whereas Bug 1 returns EIO
 * (CacheMappingResult::Failed / BadState) or kills a worker with SIGBUS.
 */
#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#define PAGE_SZ 4096u
#define N_PAGES 16u
#define FILE_SZ ((size_t)N_PAGES * PAGE_SZ)
#define N_WORKERS 4
#define PHASE_A_ITERS 300
#define PHASE_B_ITERS 300
#define LANE_STRIDE 64u

static int ensure_var_tmp(void)
{
    struct stat st;
    if (stat("/var/tmp", &st) == 0 && S_ISDIR(st.st_mode)) {
        return 0;
    }
    if (mkdir("/var/tmp", 0777) == 0 || errno == EEXIST) {
        return 0;
    }
    return -1;
}

static int create_sized_file(const char *path, size_t size)
{
    int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0666);
    if (fd < 0) {
        return -1;
    }
    if (ftruncate(fd, (off_t)size) != 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }
    return fd;
}

static void barrier_wait(int read_fd)
{
    char token = 0;
    for (;;) {
        ssize_t n = read(read_fd, &token, 1);
        if (n == 1) {
            return;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
        _exit(91);
    }
}

static int barrier_release(int write_fd, int count)
{
    for (int i = 0; i < count; i++) {
        char token = (char)(65 + i);
        for (;;) {
            ssize_t n = write(write_fd, &token, 1);
            if (n == 1) {
                break;
            }
            if (n < 0 && errno == EINTR) {
                continue;
            }
            return -1;
        }
    }
    return 0;
}

static int wait_workers(const pid_t *pids, int count, const char *phase_name)
{
    int all_ok = 1;
    for (int w = 0; w < count; w++) {
        int status = 0;
        pid_t r;
        do {
            r = waitpid(pids[w], &status, 0);
        } while (r < 0 && errno == EINTR);
        if (r != pids[w]) {
            printf("  FAIL | %s | waitpid worker %d failed errno=%d (%s)\n",
                   phase_name, w, errno, strerror(errno));
            __fail++;
            all_ok = 0;
            continue;
        }
        if (WIFSIGNALED(status)) {
            printf("  FAIL | %s | worker %d killed by signal %d\n",
                   phase_name, w, WTERMSIG(status));
            __fail++;
            all_ok = 0;
        } else if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            printf("  FAIL | %s | worker %d exited with code %d\n",
                   phase_name, w, WIFEXITED(status) ? WEXITSTATUS(status) : -1);
            __fail++;
            all_ok = 0;
        }
    }
    return all_ok;
}

static uint8_t lane_stamp(int worker, unsigned iter, unsigned page)
{
    return (uint8_t)(((unsigned)worker * 53u + iter * 13u + page * 7u) & 0xFFu);
}

static void run_phase_a_worker(int w, const char *path, int barrier_fd)
{
    int fd = open(path, O_RDWR);
    if (fd < 0) {
        fprintf(stderr, "phaseA worker %d open failed: %d (%s)\n",
                w, errno, strerror(errno));
        _exit(10 + w);
    }

    volatile uint8_t *map = mmap(NULL, FILE_SZ, PROT_READ | PROT_WRITE,
                                 MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) {
        fprintf(stderr, "phaseA worker %d initial mmap failed: %d (%s)\n",
                w, errno, strerror(errno));
        close(fd);
        _exit(20 + w);
    }

    barrier_wait(barrier_fd);
    close(barrier_fd);

    if (w < 2) {
        size_t half_sz = FILE_SZ / 2u;
        for (unsigned iter = 0; iter < PHASE_A_ITERS; iter++) {
            for (unsigned p = 0; p < N_PAGES; p++) {
                size_t off = (size_t)p * PAGE_SZ + (size_t)w * LANE_STRIDE;
                map[off] = lane_stamp(w, iter, p);
            }
            if ((iter & 3u) == 3u) {
                void *upper = (void *)(uintptr_t)(map + half_sz);
                if (munmap(upper, half_sz) != 0) {
                    fprintf(stderr, "phaseA worker %d munmap failed iter=%u: %d (%s)\n",
                            w, iter, errno, strerror(errno));
                    _exit(30 + w);
                }
                void *remapped = mmap(upper, half_sz, PROT_READ | PROT_WRITE,
                                      MAP_SHARED | MAP_FIXED, fd, (off_t)half_sz);
                if (remapped != upper) {
                    fprintf(stderr, "phaseA worker %d mmap(MAP_FIXED) failed iter=%u: %d (%s)\n",
                            w, iter, errno, strerror(errno));
                    _exit(40 + w);
                }
            }
        }
        for (unsigned p = 0; p < N_PAGES; p++) {
            size_t off = (size_t)p * PAGE_SZ + (size_t)w * LANE_STRIDE;
            map[off] = lane_stamp(w, PHASE_A_ITERS, p);
        }
    } else {
        for (unsigned iter = 0; iter < PHASE_A_ITERS; iter++) {
            /* Touch a byte on page 0 so writeback always sees a dirty page. */
            map[(size_t)w * LANE_STRIDE] = (uint8_t)(iter & 0xFFu);
            if (fdatasync(fd) != 0) {
                if (errno == EBUSY) {
                    continue;
                }
                fprintf(stderr, "phaseA worker %d fdatasync failed iter=%u: %d (%s)\n",
                        w, iter, errno, strerror(errno));
                _exit(70 + w);
            }
        }
    }

    if (munmap((void *)(uintptr_t)map, FILE_SZ) != 0) {
        fprintf(stderr, "phaseA worker %d final munmap failed: %d (%s)\n",
                w, errno, strerror(errno));
        close(fd);
        _exit(80 + w);
    }
    close(fd);
    _exit(0);
}

static void run_phase_b_worker(int w, const char *path1, const char *path2,
                               int barrier_fd)
{
    int fd1 = open(path1, O_RDWR);
    int fd2 = open(path2, O_RDWR);
    if (fd1 < 0 || fd2 < 0) {
        fprintf(stderr, "phaseB worker %d open failed: %d (%s)\n",
                w, errno, strerror(errno));
        _exit(10 + w);
    }

    barrier_wait(barrier_fd);
    close(barrier_fd);

    if (w < 2) {
        void *window = mmap(NULL, FILE_SZ, PROT_NONE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (window == MAP_FAILED) {
            fprintf(stderr, "phaseB worker %d window mmap failed: %d (%s)\n",
                    w, errno, strerror(errno));
            _exit(20 + w);
        }
        int mapped = 1;
        for (unsigned iter = 0; iter < PHASE_B_ITERS; iter++) {
            volatile uint8_t *p1 = mmap(window, FILE_SZ, PROT_READ | PROT_WRITE,
                                        MAP_SHARED | MAP_FIXED, fd1, 0);
            if (p1 != window) {
                fprintf(stderr, "phaseB worker %d mmap(fd1, MAP_FIXED) failed iter=%u: %d (%s)\n",
                        w, iter, errno, strerror(errno));
                _exit(30 + w);
            }
            mapped = 1;
            for (unsigned pg = 0; pg < N_PAGES; pg++) {
                size_t off = (size_t)pg * PAGE_SZ + (size_t)w * LANE_STRIDE;
                p1[off] = (uint8_t)((iter + pg + (unsigned)w) & 0xFFu);
            }
            if ((iter & 1u) == 0u) {
                volatile uint8_t *p2 = mmap(window, FILE_SZ, PROT_READ | PROT_WRITE,
                                            MAP_SHARED | MAP_FIXED, fd2, 0);
                if (p2 != window) {
                    fprintf(stderr, "phaseB worker %d mmap(fd2, MAP_FIXED) failed iter=%u: %d (%s)\n",
                            w, iter, errno, strerror(errno));
                    _exit(40 + w);
                }
                p2[(size_t)(iter % N_PAGES) * PAGE_SZ] = (uint8_t)(iter & 0xFFu);
            } else {
                if (munmap(window, FILE_SZ) != 0) {
                    fprintf(stderr, "phaseB worker %d munmap failed iter=%u: %d (%s)\n",
                            w, iter, errno, strerror(errno));
                    _exit(50 + w);
                }
                mapped = 0;
            }
        }
        if (mapped && munmap(window, FILE_SZ) != 0) {
            fprintf(stderr, "phaseB worker %d cleanup munmap failed: %d (%s)\n",
                    w, errno, strerror(errno));
            _exit(60 + w);
        }
    } else {
        volatile uint8_t *map1 = mmap(NULL, FILE_SZ, PROT_READ | PROT_WRITE,
                                      MAP_SHARED, fd1, 0);
        if (map1 == MAP_FAILED) {
            fprintf(stderr, "phaseB worker %d mmap(fd1) failed: %d (%s)\n",
                    w, errno, strerror(errno));
            _exit(70 + w);
        }
        for (unsigned iter = 0; iter < PHASE_B_ITERS; iter++) {
            size_t off = (size_t)(iter % N_PAGES) * PAGE_SZ + (size_t)w * LANE_STRIDE;
            map1[off] = (uint8_t)(iter & 0xFFu);
            if (fdatasync(fd1) != 0) {
                if (errno == EBUSY) {
                    continue;
                }
                fprintf(stderr, "phaseB worker %d fdatasync(fd1) failed iter=%u: %d (%s)\n",
                        w, iter, errno, strerror(errno));
                _exit(80 + w);
            }
        }
        if (munmap((void *)(uintptr_t)map1, FILE_SZ) != 0) {
            _exit(95 + w);
        }
    }

    close(fd1);
    close(fd2);
    _exit(0);
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    TEST_START("bugfix-mmap-fault-writeback-race");

    CHECK(ensure_var_tmp() == 0, "/var/tmp directory available for ext4 test");

    char path1[128];
    char path2[128];
    long pid = (long)getpid();
    snprintf(path1, sizeof(path1), "/var/tmp/bug1_wb_race_%ld_a.bin", pid);
    snprintf(path2, sizeof(path2), "/var/tmp/bug1_wb_race_%ld_b.bin", pid);

    int fd1 = create_sized_file(path1, FILE_SZ);
    int fd2 = create_sized_file(path2, FILE_SZ);
    CHECK(fd1 >= 0, "create primary ext4 test file");
    CHECK(fd2 >= 0, "create secondary ext4 test file");
    if (fd1 >= 0) {
        close(fd1);
    }
    if (fd2 >= 0) {
        close(fd2);
    }

    printf("\n--- Phase A: Fault write-enable vs fdatasync ---\n");
    {
        int pipefd[2];
        CHECK(pipe(pipefd) == 0, "phase A barrier pipe");

        pid_t pids[N_WORKERS];
        int forked = 0;
        int fork_ok = 1;
        for (int w = 0; w < N_WORKERS; w++) {
            pids[w] = fork();
            if (pids[w] < 0) {
                fork_ok = 0;
                break;
            }
            if (pids[w] == 0) {
                close(pipefd[1]);
                run_phase_a_worker(w, path1, pipefd[0]);
            }
            forked++;
        }
        close(pipefd[0]);
        CHECK(fork_ok, "phase A fork all workers");
        CHECK(barrier_release(pipefd[1], forked) == 0, "phase A release barrier");
        close(pipefd[1]);

        CHECK(wait_workers(pids, forked, "phaseA") && fork_ok,
              "phase A all workers exited cleanly without signal/error");

        int vfd = open(path1, O_RDWR);
        CHECK(vfd >= 0, "phase A open for verification");
        if (vfd >= 0) {
            uint8_t *vmap = mmap(NULL, FILE_SZ, PROT_READ | PROT_WRITE, MAP_SHARED, vfd, 0);
            uint8_t *buf = malloc(FILE_SZ);
            CHECK(vmap != MAP_FAILED, "phase A mmap read verify");
            CHECK(buf != NULL, "phase A allocate pread buffer");
            if (vmap != MAP_FAILED && buf != NULL) {
                CHECK(msync(vmap, FILE_SZ, MS_SYNC) == 0,
                      "phase A quiescent post-race msync(MS_SYNC)");
                CHECK(fdatasync(vfd) == 0,
                      "phase A quiescent post-race fdatasync");
                ssize_t nread = pread(vfd, buf, FILE_SZ, 0);
                CHECK(nread == (ssize_t)FILE_SZ, "phase A pread full file");
                int match_ok = 1;
                for (unsigned p = 0; p < N_PAGES; p++) {
                    for (int w = 0; w < 2; w++) {
                        size_t off = (size_t)p * PAGE_SZ + (size_t)w * LANE_STRIDE;
                        uint8_t exp = lane_stamp(w, PHASE_A_ITERS, p);
                        if (vmap[off] != exp || buf[off] != exp) {
                            printf("  FAIL | phaseA verify mismatch page=%u w=%d exp=%u mmap=%u pread=%u\n",
                                   p, w, (unsigned)exp, (unsigned)vmap[off], (unsigned)buf[off]);
                            match_ok = 0;
                        }
                    }
                }
                CHECK(match_ok, "phase A mmap and pread data match deterministic final stamps");
            }
            free(buf);
            if (vmap != MAP_FAILED) {
                munmap(vmap, FILE_SZ);
            }
            close(vfd);
        }
    }

    printf("\n--- Phase B: Stale rmap snapshot vs MAP_FIXED/munmap/fdatasync ---\n");
    {
        int pipefd[2];
        CHECK(pipe(pipefd) == 0, "phase B barrier pipe");

        pid_t pids[N_WORKERS];
        int forked = 0;
        int fork_ok = 1;
        for (int w = 0; w < N_WORKERS; w++) {
            pids[w] = fork();
            if (pids[w] < 0) {
                fork_ok = 0;
                break;
            }
            if (pids[w] == 0) {
                close(pipefd[1]);
                run_phase_b_worker(w, path1, path2, pipefd[0]);
            }
            forked++;
        }
        close(pipefd[0]);
        CHECK(fork_ok, "phase B fork all workers");
        CHECK(barrier_release(pipefd[1], forked) == 0, "phase B release barrier");
        close(pipefd[1]);

        CHECK(wait_workers(pids, forked, "phaseB") && fork_ok,
              "phase B all workers exited cleanly without signal/error");

        int vfd = open(path1, O_RDWR);
        CHECK(vfd >= 0, "phase B open for quiescent sync");
        if (vfd >= 0) {
            CHECK(fdatasync(vfd) == 0, "phase B quiescent post-race fdatasync");
            close(vfd);
        }
    }

    CHECK(unlink(path1) == 0, "unlink primary ext4 test file");
    CHECK(unlink(path2) == 0, "unlink secondary ext4 test file");

    TEST_DONE();
}
