// Deterministic SMP coverage for shared-mm permission transitions.
//
// The worker first caches a writable translation on another CPU, then blocks
// in read(). The controller removes write permission and wakes that exact
// syscall, so the kernel-to-user copy must observe the new permission. After
// write permission is restored, the worker yields and writes through the same
// VA. A separate fork phase verifies that kernel user-copy resolves COW without
// modifying the parent's frame on both CPUs.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

enum { PAGE_SIZE = 4096 };

struct shared_mm_probe {
    pthread_barrier_t phase;
    char *page;
    int wake_pipe[2];
    int worker_cpu;
    _Atomic pid_t worker_tid;
    _Atomic int worker_error;
    _Atomic int abort_write_probe;
    ssize_t protected_read_result;
    int protected_read_errno;
};

static int pin_to_cpu(int cpu)
{
    cpu_set_t affinity;
    CPU_ZERO(&affinity);
    CPU_SET(cpu, &affinity);
    if (sched_setaffinity(0, sizeof(affinity), &affinity) != 0)
        return -1;
    return sched_getcpu() == cpu ? 0 : -1;
}

static int cross_barrier(pthread_barrier_t *barrier)
{
    int result = pthread_barrier_wait(barrier);
    return result == 0 || result == PTHREAD_BARRIER_SERIAL_THREAD ? 0 : -1;
}

static int task_is_sleeping(pid_t tid)
{
    char path[64];
    int length = snprintf(path, sizeof(path), "/proc/self/task/%ld/status",
                          (long)tid);
    if (length < 0 || (size_t)length >= sizeof(path)) {
        errno = ENAMETOOLONG;
        return -1;
    }

    FILE *status = fopen(path, "r");
    if (status == NULL)
        return -1;

    char line[128];
    int sleeping = 0;
    while (fgets(line, sizeof(line), status) != NULL) {
        if (strncmp(line, "State:\tS", 8) == 0) {
            sleeping = 1;
            break;
        }
    }
    fclose(status);
    return sleeping;
}

static int wait_until_task_sleeps(pid_t tid)
{
    for (int attempt = 0; attempt < 500; ++attempt) {
        int sleeping = task_is_sleeping(tid);
        if (sleeping != 0)
            return sleeping;
        usleep(10000);
    }
    errno = ETIMEDOUT;
    return 0;
}

static void *shared_mm_worker(void *opaque)
{
    struct shared_mm_probe *probe = opaque;
    atomic_store_explicit(&probe->worker_tid, (pid_t)syscall(SYS_gettid),
                          memory_order_release);
    if (pin_to_cpu(probe->worker_cpu) != 0)
        atomic_store_explicit(&probe->worker_error, 1,
                              memory_order_release);

    // Publish a writable translation in the remote CPU's TLB.
    probe->page[0] = 'W';
    sched_yield();
    if (cross_barrier(&probe->phase) != 0) {
        atomic_store_explicit(&probe->worker_error, 2,
                              memory_order_release);
        return NULL;
    }

    // The controller observes this thread sleeping in /proc before changing
    // the PTE, then supplies one byte. copy_to_user must fault against
    // PROT_READ when this blocked syscall resumes.
    errno = 0;
    probe->protected_read_result = read(probe->wake_pipe[0], probe->page, 1);
    probe->protected_read_errno = errno;
    if (cross_barrier(&probe->phase) != 0) {
        atomic_store_explicit(&probe->worker_error, 3,
                              memory_order_release);
        return NULL;
    }

    // Wait until the controller has restored write permission.
    if (cross_barrier(&probe->phase) != 0) {
        atomic_store_explicit(&probe->worker_error, 4,
                              memory_order_release);
        return NULL;
    }
    if (!atomic_load_explicit(&probe->abort_write_probe,
                              memory_order_acquire)) {
        sched_yield();
        probe->page[0] = 'R';
    }
    if (cross_barrier(&probe->phase) != 0)
        atomic_store_explicit(&probe->worker_error, 5,
                              memory_order_release);
    return NULL;
}

static int shared_mm_permission_transition(int controller_cpu, int worker_cpu)
{
    struct shared_mm_probe probe = {
        .page = MAP_FAILED,
        .wake_pipe = {-1, -1},
        .worker_cpu = worker_cpu,
        .protected_read_result = -2,
    };
    int pipe_ready = 0;
    int barrier_ready = 0;
    int worker_ready = 0;
    int failed = 0;
    int completed = 0;
    int page_is_protected = 0;
    pthread_t worker;

    probe.page = mmap(NULL, PAGE_SIZE, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (probe.page == MAP_FAILED || pipe(probe.wake_pipe) != 0) {
        perror("shared-mm setup");
        goto cleanup;
    }
    pipe_ready = 1;
    if (pthread_barrier_init(&probe.phase, NULL, 2) != 0) {
        perror("shared-mm barrier setup");
        goto cleanup;
    }
    barrier_ready = 1;
    probe.page[0] = 'I';

    if (pthread_create(&worker, NULL, shared_mm_worker, &probe) != 0) {
        fprintf(stderr, "shared-mm worker setup failed\n");
        goto cleanup;
    }
    worker_ready = 1;
    if (pin_to_cpu(controller_cpu) != 0)
        failed = 1;
    if (cross_barrier(&probe.phase) != 0)
        failed = 1;

    pid_t worker_tid =
        atomic_load_explicit(&probe.worker_tid, memory_order_acquire);
    if (probe.page[0] != 'W' || worker_tid <= 0 ||
        atomic_load_explicit(&probe.worker_error, memory_order_acquire) != 0 ||
        wait_until_task_sleeps(worker_tid) != 1) {
        perror("shared-mm blocked-state verification");
        failed = 1;
    }
    if (mprotect(probe.page, PAGE_SIZE, PROT_READ) != 0) {
        perror("shared-mm protect phase");
        failed = 1;
    } else {
        page_is_protected = 1;
    }
    if (write(probe.wake_pipe[1], "X", 1) != 1) {
        // Closing the writer still releases a blocked read, so the thread can
        // finish the protocol and be joined on every failure path.
        close(probe.wake_pipe[1]);
        probe.wake_pipe[1] = -1;
        failed = 1;
    }
    if (cross_barrier(&probe.phase) != 0) {
        perror("shared-mm protect/wake phase");
        failed = 1;
    }
    if (probe.protected_read_result != -1 ||
        probe.protected_read_errno != EFAULT || probe.page[0] != 'W') {
        fprintf(stderr,
                "stale writable translation: read=%zd errno=%d value=%d\n",
                probe.protected_read_result, probe.protected_read_errno,
                probe.page[0]);
        failed = 1;
    }

    if (page_is_protected &&
        mprotect(probe.page, PAGE_SIZE, PROT_READ | PROT_WRITE) != 0) {
        perror("shared-mm restore phase");
        atomic_store_explicit(&probe.abort_write_probe, 1,
                              memory_order_release);
        failed = 1;
    }
    if (cross_barrier(&probe.phase) != 0 || cross_barrier(&probe.phase) != 0)
        failed = 1;

    if (pthread_join(worker, NULL) != 0)
        failed = 1;
    worker_ready = 0;
    if (atomic_load_explicit(&probe.worker_error, memory_order_acquire) != 0 ||
        (!atomic_load_explicit(&probe.abort_write_probe,
                               memory_order_acquire) &&
         probe.page[0] != 'R'))
        failed = 1;
    completed = 1;

cleanup:
    if (worker_ready) {
        if (probe.wake_pipe[1] >= 0)
            close(probe.wake_pipe[1]);
        pthread_join(worker, NULL);
    }
    if (barrier_ready)
        pthread_barrier_destroy(&probe.phase);
    if (pipe_ready) {
        close(probe.wake_pipe[0]);
        if (probe.wake_pipe[1] >= 0)
            close(probe.wake_pipe[1]);
    }
    if (probe.page != MAP_FAILED)
        munmap(probe.page, PAGE_SIZE);
    return failed || !completed ? -1 : 0;
}

static int cow_kernel_copy_on_cpu(int cpu)
{
    static const char payload[] = "MM-COW-OK";
    int data[2];
    if (pipe(data) != 0)
        return -1;

    char *page = mmap(NULL, PAGE_SIZE, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (page == MAP_FAILED)
        return -1;
    page[0] = 'P';

    pid_t child = fork();
    if (child == 0) {
        close(data[1]);
        if (pin_to_cpu(cpu) != 0)
            _exit(10);
        size_t received = 0;
        while (received < sizeof(payload)) {
            ssize_t count = read(data[0], page + received,
                                 sizeof(payload) - received);
            if (count <= 0)
                _exit(11);
            received += (size_t)count;
        }
        _exit(memcmp(page, payload, sizeof(payload)) == 0 ? 0 : 12);
    }
    if (child < 0)
        return -1;

    close(data[0]);
    int write_ok = write(data[1], payload, sizeof(payload)) ==
                   (ssize_t)sizeof(payload);
    close(data[1]);
    int status = 0;
    int wait_ok = waitpid(child, &status, 0) == child;
    int ok = write_ok && wait_ok && WIFEXITED(status) &&
             WEXITSTATUS(status) == 0 && page[0] == 'P';
    munmap(page, PAGE_SIZE);
    return ok ? 0 : -1;
}

static int fixed_replacement_clears_nonpresent_leaf(void)
{
    void *guard = mmap(NULL, 2 * PAGE_SIZE, PROT_NONE,
                       MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (guard == MAP_FAILED)
        return -1;

    void *target = (char *)guard + PAGE_SIZE;
    void *replacement = mmap(target, PAGE_SIZE, PROT_NONE,
                             MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (replacement != target) {
        munmap(guard, 2 * PAGE_SIZE);
        return -1;
    }
    if (munmap(guard, 2 * PAGE_SIZE) != 0)
        return -1;

    guard = mmap(NULL, 2 * PAGE_SIZE, PROT_NONE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (guard == MAP_FAILED)
        return -1;

    target = (char *)guard + PAGE_SIZE;
    replacement = mmap(target, PAGE_SIZE, PROT_NONE,
                       MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    int replaced = replacement == target;
    int unmapped = munmap(guard, 2 * PAGE_SIZE) == 0;
    return replaced && unmapped ? 0 : -1;
}

static int private_discard_refault(void)
{
    const size_t length = 64 * PAGE_SIZE;
    unsigned char *pages = (void *)syscall(SYS_mmap, NULL, length,
        PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (pages == MAP_FAILED)
        return -1;

    int result = -1;
    for (size_t offset = 0; offset < length; offset += PAGE_SIZE)
        pages[offset] = 0x5a;
    pid_t child = fork();
    if (child == 0) {
        // Repeated retirement/refault reuses physical frames in the same COW
        // source while the parent retains its original private pages.
        for (int pass = 0; pass < 8; ++pass) {
            if (syscall(SYS_madvise, pages, length, MADV_DONTNEED) != 0)
                _exit(1);
            for (size_t offset = 0; offset < length; offset += PAGE_SIZE) {
                if (pages[offset] != 0)
                    _exit(2);
                pages[offset] = 0xa5;
            }
        }
        _exit(0);
    }
    if (child > 0) {
        int status = 0;
        if (waitpid(child, &status, 0) == child && WIFEXITED(status) &&
            WEXITSTATUS(status) == 0) {
            result = 0;
            for (size_t offset = 0; offset < length; offset += PAGE_SIZE)
                if (pages[offset] != 0x5a)
                    result = -1;
        }
    }
    if (syscall(SYS_munmap, pages, length) != 0)
        result = -1;
    return result;
}

// Keep the parent on one CPU while the child leaves file mappings on the other
// CPUs. This is a synchronization/content smoke check after exit, not a
// discriminating test of proactive lazy-MM eviction: unrelated userspace can
// run on those CPUs and release the leases even without the notification.
static int exited_file_mapping_sync(int controller_cpu, const cpu_set_t *allowed)
{
    char path[] = "/root/mm-exit-sync-XXXXXX";
    int fd = mkstemp(path);
    if (fd < 0)
        return -1;
    int result = -1;
    if (ftruncate(fd, PAGE_SIZE) != 0 || pin_to_cpu(controller_cpu) != 0)
        goto cleanup;

    pid_t child = fork();
    if (child == 0) {
        if (pwrite(fd, "R", 1, 0) != 1)
            _exit(11);
        const volatile char *page = mmap(NULL, PAGE_SIZE, PROT_READ,
                                        MAP_PRIVATE, fd, 0);
        if (page == MAP_FAILED)
            _exit(12);
        for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
            if (cpu == controller_cpu || !CPU_ISSET(cpu, allowed))
                continue;
            if (pin_to_cpu(cpu) != 0)
                _exit(10);
            if (page[0] != 'R')
                _exit(13);
        }
        // Leave the private file mapping alive until exit so synchronization
        // also exercises teardown; the file was dirtied through pwrite above.
        _exit(0);
    }
    if (child < 0)
        goto cleanup;
    int status;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0)
        goto cleanup;
    printf("SYNC: exited private file mapping on remote CPUs\n");
    fflush(stdout);
    if (fsync(fd) != 0)
        goto cleanup;
    char value = 0;
    if (pread(fd, &value, 1, 0) == 1 && value == 'R')
        result = 0;

cleanup:
    close(fd);
    unlink(path);
    return result;
}

enum {
    SHARED_FILE_PAGES = 8,
    SHARED_FILE_SIZE = SHARED_FILE_PAGES * PAGE_SIZE,
    SHARED_FILE_MAX_WORKERS = 4,
    SHARED_FILE_WRITERS = 2,
    SHARED_FILE_MAX_SYNCERS = SHARED_FILE_MAX_WORKERS - SHARED_FILE_WRITERS,
    SHARED_FILE_LANE_STRIDE = 64,
    SHARED_FILE_TAG_OFF = 0,
    SHARED_FILE_SENTINEL_START =
        (SHARED_FILE_MAX_WORKERS + 1) * SHARED_FILE_LANE_STRIDE,
    SHARED_FILE_SYNC_ITERS = 128,
    SHARED_FILE_MIN_WRITER_ITERS = 64,
    SHARED_FILE_MAX_WRITER_ITERS = 200000,
    SHARED_FILE_MAX_EBUSY_RETRIES = 64,
    SHARED_FILE_MIN_WORKER_SYNC_COMPLETIONS = 1,
    SHARED_FILE_MIN_TOTAL_SYNC_COMPLETIONS = 16,
    SHARED_FILE_MIN_CONCURRENT_SYNC_COMPLETIONS = 16,
    PRIMARY_TAG_BASE = 0x10,
    PRIMARY_SENTINEL = 0x2A,
    PRIMARY_ITER_BASE = 0x40,
    PRIMARY_FINAL_BASE = 0x60,
    SECONDARY_TAG_BASE = 0x90,
    SECONDARY_SENTINEL = 0xAA,
    SECONDARY_ITER_BASE = 0xC0,
    SECONDARY_FINAL_BASE = 0xE0,
};

struct sync_worker_stats {
    _Atomic unsigned completed;
    _Atomic unsigned concurrent;
    _Atomic unsigned ebusy_retries;
    _Atomic unsigned ebusy_exhausted;
};

struct shared_file_race_ctrl {
    _Atomic int writers_active;
    _Atomic int syncers_active;
    _Atomic int abort_race;
    struct sync_worker_stats sync_stats[SHARED_FILE_MAX_SYNCERS];
};

_Static_assert(sizeof(struct shared_file_race_ctrl) <= PAGE_SIZE,
               "shared file race control block exceeds one page");
_Static_assert((size_t)SHARED_FILE_SENTINEL_START < (size_t)PAGE_SIZE,
               "worker lanes exceed page size");

static size_t shared_file_lane_offset(unsigned page, int worker)
{
    return (size_t)page * PAGE_SIZE +
           (size_t)(worker + 1) * SHARED_FILE_LANE_STRIDE;
}

static uint8_t shared_file_page_tag(int is_secondary, unsigned page)
{
    unsigned base = is_secondary ? SECONDARY_TAG_BASE : PRIMARY_TAG_BASE;
    return (uint8_t)(base | (page & 0x0Fu));
}

static uint8_t shared_file_stamp(int is_secondary, int is_final, int worker,
                                 unsigned iter, unsigned page)
{
    unsigned base = is_secondary
                        ? (is_final ? SECONDARY_FINAL_BASE : SECONDARY_ITER_BASE)
                        : (is_final ? PRIMARY_FINAL_BASE : PRIMARY_ITER_BASE);
    unsigned mul_w = is_secondary ? 17u : 13u;
    unsigned mul_i = is_secondary ? 11u : 7u;
    unsigned mul_p = is_secondary ? 5u : 3u;
    unsigned payload =
        ((unsigned)worker * mul_w + (is_final ? 0u : iter * mul_i) +
         page * mul_p) &
        0x1Fu;
    return (uint8_t)(base | payload);
}

static void close_fd_if_open(int *fd)
{
    if (*fd >= 0) {
        close(*fd);
        *fd = -1;
    }
}

static int ensure_var_tmp(void)
{
    struct stat st;
    if (stat("/var/tmp", &st) != 0) {
        if (mkdir("/var/tmp", 0777) != 0 && errno != EEXIST)
            return -1;
        if (stat("/var/tmp", &st) != 0)
            return -1;
    }
    if (!S_ISDIR(st.st_mode)) {
        errno = ENOTDIR;
        return -1;
    }
    return 0;
}

static int rw_full(int fd, uint8_t *buf, size_t len, off_t offset, int is_write)
{
    size_t done = 0;
    while (done < len) {
        ssize_t n = is_write
                        ? pwrite(fd, buf + done, len - done,
                                 offset + (off_t)done)
                        : pread(fd, buf + done, len - done,
                                offset + (off_t)done);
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

static int create_backing_file(char *path_tmpl, int is_secondary)
{
    uint8_t sentinel = is_secondary ? SECONDARY_SENTINEL : PRIMARY_SENTINEL;
    int fd = mkstemp(path_tmpl);
    if (fd < 0)
        return -1;

    uint8_t page_buf[PAGE_SIZE];
    int ok = 0;
    if (ftruncate(fd, (off_t)SHARED_FILE_SIZE) != 0)
        goto cleanup;
    for (unsigned p = 0; p < SHARED_FILE_PAGES; ++p) {
        memset(page_buf, sentinel, sizeof(page_buf));
        page_buf[SHARED_FILE_TAG_OFF] = shared_file_page_tag(is_secondary, p);
        if (rw_full(fd, page_buf, sizeof(page_buf),
                    (off_t)((size_t)p * PAGE_SIZE), 1) != 0)
            goto cleanup;
    }
    if (fdatasync(fd) == 0)
        ok = 1;

cleanup:
    {
        int saved_errno = errno;
        if (close(fd) != 0) {
            if (ok)
                saved_errno = errno;
            ok = 0;
        }
        if (!ok) {
            unlink(path_tmpl);
            errno = saved_errno;
            return -1;
        }
    }
    return 0;
}

static int write_pipe_tokens(int fd, char token, int count)
{
    for (int i = 0; i < count; ++i) {
        ssize_t n;
        do {
            n = write(fd, &token, 1);
        } while (n < 0 && errno == EINTR);
        if (n != 1)
            return -1;
    }
    return 0;
}

static int read_pipe_tokens(int fd, int expected_count, char expected_token)
{
    int received = 0;
    while (received < expected_count) {
        char token = 0;
        ssize_t n = read(fd, &token, 1);
        if (n == 1) {
            if (token != expected_token)
                return -1;
            ++received;
        } else if (n == 0) {
            break;
        } else if (errno != EINTR) {
            return -1;
        }
    }
    return received;
}

// Returns 1 to start the race, 0 if the parent aborted startup, or -1 on error.
static int worker_handshake(int *ready_fd, int *go_fd)
{
    int wrote = write_pipe_tokens(*ready_fd, 'R', 1) == 0;
    close_fd_if_open(ready_fd);
    if (!wrote) {
        close_fd_if_open(go_fd);
        return -1;
    }
    char token = 0;
    ssize_t n;
    do {
        n = read(*go_fd, &token, 1);
    } while (n < 0 && errno == EINTR);
    close_fd_if_open(go_fd);
    if (n < 0)
        return -1;
    return n == 1 && token == 'G' ? 1 : 0;
}

static int check_and_stamp_page(volatile uint8_t *map, int is_secondary,
                                int is_final, int worker, unsigned iter,
                                unsigned page, uint8_t *expected_slot,
                                const char *who)
{
    uint8_t tag = map[(size_t)page * PAGE_SIZE + SHARED_FILE_TAG_OFF];
    uint8_t exp_tag = shared_file_page_tag(is_secondary, page);
    size_t off = shared_file_lane_offset(page, worker);
    uint8_t cur = map[off];
    if (tag != exp_tag || cur != *expected_slot) {
        fprintf(stderr,
                "%s worker %d mismatch iter=%u page=%u tag=0x%02x/0x%02x lane=0x%02x/0x%02x\n",
                who, worker, iter, page, (unsigned)tag, (unsigned)exp_tag,
                (unsigned)cur, (unsigned)*expected_slot);
        return -1;
    }
    uint8_t next = shared_file_stamp(is_secondary, is_final, worker, iter, page);
    map[off] = next;
    if (is_final && map[off] != next) {
        fprintf(stderr, "%s worker %d final readback mismatch page=%u\n",
                who, worker, page);
        return -1;
    }
    *expected_slot = next;
    return 0;
}

static int stamp_all_pages(volatile uint8_t *map, int is_secondary,
                           int is_final, int worker, unsigned iter,
                           uint8_t *expected, const char *who)
{
    for (unsigned p = 0; p < SHARED_FILE_PAGES; ++p) {
        if (check_and_stamp_page(map, is_secondary, is_final, worker, iter, p,
                                 &expected[p], who) != 0)
            return -1;
    }
    return 0;
}

static int verify_untouched_sentinels(const volatile uint8_t *map,
                                      uint8_t sentinel, int worker,
                                      unsigned iter, const char *who)
{
    for (unsigned p = 0; p < SHARED_FILE_PAGES; ++p) {
        size_t base = (size_t)p * PAGE_SIZE;
        for (size_t off = SHARED_FILE_SENTINEL_START; off < PAGE_SIZE; ++off) {
            uint8_t got = map[base + off];
            if (got != sentinel) {
                fprintf(stderr,
                        "%s worker %d sentinel mismatch iter=%u page=%u off=%zu got=0x%02x exp=0x%02x\n",
                        who, worker, iter, p, off, (unsigned)got,
                        (unsigned)sentinel);
                return -1;
            }
        }
    }
    return 0;
}

// Writeback protection acquires peer address-space locks non-blockingly and
// may transiently return EBUSY while mappings mutate or another sync holds a
// writeback lease. Retry only EBUSY up to a fixed bound with brief backoff so
// retries can span an active peer lock/writeback window; any other error fails
// immediately.
static int fdatasync_bounded_ebusy(int fd, int worker, unsigned max_retries,
                                   unsigned *ebusy_retries)
{
    unsigned phase_us = (unsigned)(worker & 1) * 50u;
    for (unsigned attempt = 0; attempt <= max_retries; ++attempt) {
        if (fdatasync(fd) == 0)
            return 0;
        if (errno != EBUSY)
            return -1;
        ++(*ebusy_retries);
        if (attempt == max_retries)
            break;
        if (attempt < 4u)
            sched_yield();
        else if (attempt < 16u)
            usleep(100u + phase_us);
        else if (attempt < 32u)
            usleep(250u + phase_us);
        else
            usleep(500u + phase_us);
    }
    errno = EBUSY;
    return 1;
}

static void run_shared_file_syncer(int worker, int worker_cpu, const char *path,
                                   int ready_fd, int go_fd,
                                   struct shared_file_race_ctrl *ctrl)
{
    int fd = -1;
    volatile uint8_t *map = MAP_FAILED;
    int exit_code = 0;
    int sync_idx = worker - SHARED_FILE_WRITERS;

    if (pin_to_cpu(worker_cpu) != 0 || (fd = open(path, O_RDWR)) < 0 ||
        (map = mmap(NULL, SHARED_FILE_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED,
                    fd, 0)) == MAP_FAILED) {
        fprintf(stderr, "shared-file syncer %d setup failed: %s\n",
                worker, strerror(errno));
        exit_code = 10 + worker;
        close_fd_if_open(&ready_fd);
        close_fd_if_open(&go_fd);
        goto cleanup;
    }

    int start = worker_handshake(&ready_fd, &go_fd);
    if (start <= 0) {
        exit_code = start < 0 ? 25 + worker : 0;
        goto cleanup;
    }

    uint8_t expected[SHARED_FILE_PAGES];
    memset(expected, PRIMARY_SENTINEL, sizeof(expected));
    unsigned completed = 0, concurrent = 0, ebusy_retries = 0, exhausted = 0;

    for (unsigned iter = 0; iter < SHARED_FILE_SYNC_ITERS; ++iter) {
        if (atomic_load_explicit(&ctrl->abort_race, memory_order_acquire) != 0)
            break;
        unsigned p = iter % SHARED_FILE_PAGES;
        if (check_and_stamp_page(map, 0, 0, worker, iter, p, &expected[p],
                                 "shared-file syncer") != 0) {
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            exit_code = 60 + worker;
            break;
        }
        int writers_running =
            atomic_load_explicit(&ctrl->writers_active, memory_order_acquire) > 0;
        int rc = fdatasync_bounded_ebusy(fd, worker,
                                         SHARED_FILE_MAX_EBUSY_RETRIES,
                                         &ebusy_retries);
        if (rc == 0) {
            ++completed;
            if (writers_running)
                ++concurrent;
        } else if (rc > 0) {
            ++exhausted;
        } else {
            fprintf(stderr,
                    "shared-file syncer %d fdatasync failed iter=%u: errno=%d (%s)\n",
                    worker, iter, errno, strerror(errno));
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            exit_code = 70 + worker;
            break;
        }
    }

    atomic_store_explicit(&ctrl->sync_stats[sync_idx].completed, completed,
                          memory_order_release);
    atomic_store_explicit(&ctrl->sync_stats[sync_idx].concurrent, concurrent,
                          memory_order_release);
    atomic_store_explicit(&ctrl->sync_stats[sync_idx].ebusy_retries,
                          ebusy_retries, memory_order_release);
    atomic_store_explicit(&ctrl->sync_stats[sync_idx].ebusy_exhausted,
                          exhausted, memory_order_release);

    if (exit_code == 0 &&
        atomic_load_explicit(&ctrl->abort_race, memory_order_acquire) == 0) {
        if (completed < SHARED_FILE_MIN_WORKER_SYNC_COMPLETIONS) {
            fprintf(stderr,
                    "shared-file syncer %d insufficient fdatasync progress: completed=%u min=%u ebusy_retries=%u ebusy_exhausted=%u\n",
                    worker, completed,
                    (unsigned)SHARED_FILE_MIN_WORKER_SYNC_COMPLETIONS,
                    ebusy_retries, exhausted);
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            exit_code = 75 + worker;
        } else if (stamp_all_pages(map, 0, 1, worker, 0, expected,
                                   "shared-file syncer") != 0) {
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            exit_code = 78 + worker;
        }
    }
    atomic_fetch_sub_explicit(&ctrl->syncers_active, 1, memory_order_acq_rel);

cleanup:
    if (map != MAP_FAILED &&
        munmap((void *)(uintptr_t)map, SHARED_FILE_SIZE) != 0 &&
        exit_code == 0)
        exit_code = 80 + worker;
    close_fd_if_open(&fd);
    munmap(ctrl, PAGE_SIZE);
    _exit(exit_code);
}

static void run_fault_writeback_writer(int worker, int worker_cpu,
                                       const char *primary_path,
                                       const char *secondary_path,
                                       int ready_fd, int go_fd,
                                       struct shared_file_race_ctrl *ctrl)
{
    (void)secondary_path;
    int fd = -1;
    volatile uint8_t *map = MAP_FAILED;
    int upper_mapped = 0;
    int exit_code = 0;

    if (pin_to_cpu(worker_cpu) != 0 || (fd = open(primary_path, O_RDWR)) < 0 ||
        (map = mmap(NULL, SHARED_FILE_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED,
                    fd, 0)) == MAP_FAILED) {
        fprintf(stderr, "fault-writeback writer %d setup failed: %s\n",
                worker, strerror(errno));
        exit_code = 10 + worker;
        close_fd_if_open(&ready_fd);
        close_fd_if_open(&go_fd);
        goto cleanup;
    }
    upper_mapped = 1;

    int start = worker_handshake(&ready_fd, &go_fd);
    if (start <= 0) {
        exit_code = start < 0 ? 25 + worker : 0;
        goto cleanup;
    }

    uint8_t expected[SHARED_FILE_PAGES];
    memset(expected, PRIMARY_SENTINEL, sizeof(expected));
    size_t half_sz = SHARED_FILE_SIZE / 2u;

    for (unsigned iter = 0; iter < SHARED_FILE_MAX_WRITER_ITERS; ++iter) {
        if (atomic_load_explicit(&ctrl->abort_race, memory_order_acquire) != 0)
            break;
        if (iter >= SHARED_FILE_MIN_WRITER_ITERS &&
            atomic_load_explicit(&ctrl->syncers_active, memory_order_acquire) == 0)
            break;
        if (stamp_all_pages(map, 0, 0, worker, iter, expected,
                            "fault-writeback") != 0 ||
            verify_untouched_sentinels(map, PRIMARY_SENTINEL, worker, iter,
                                       "fault-writeback") != 0) {
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            exit_code = 30 + worker;
            break;
        }
        if ((iter & 15u) == 15u) {
            void *upper = (void *)(uintptr_t)(map + half_sz);
            if (munmap(upper, half_sz) != 0) {
                fprintf(stderr,
                        "fault-writeback writer %d munmap failed iter=%u: %s\n",
                        worker, iter, strerror(errno));
                atomic_store_explicit(&ctrl->abort_race, 1,
                                      memory_order_release);
                exit_code = 35 + worker;
                break;
            }
            upper_mapped = 0;
            if (mmap(upper, half_sz, PROT_READ | PROT_WRITE,
                     MAP_SHARED | MAP_FIXED, fd, (off_t)half_sz) != upper) {
                fprintf(stderr,
                        "fault-writeback writer %d mmap(MAP_FIXED) failed iter=%u: %s\n",
                        worker, iter, strerror(errno));
                atomic_store_explicit(&ctrl->abort_race, 1,
                                      memory_order_release);
                exit_code = 40 + worker;
                break;
            }
            upper_mapped = 1;
            sched_yield();
        }
    }

    if (exit_code == 0 &&
        atomic_load_explicit(&ctrl->abort_race, memory_order_acquire) == 0 &&
        stamp_all_pages(map, 0, 1, worker, 0, expected,
                        "fault-writeback") != 0) {
        atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
        exit_code = 45 + worker;
    }
    atomic_fetch_sub_explicit(&ctrl->writers_active, 1, memory_order_acq_rel);

cleanup:
    if (map != MAP_FAILED) {
        size_t sz = upper_mapped ? SHARED_FILE_SIZE : SHARED_FILE_SIZE / 2u;
        if (munmap((void *)(uintptr_t)map, sz) != 0 && exit_code == 0)
            exit_code = 80 + worker;
    }
    close_fd_if_open(&fd);
    munmap(ctrl, PAGE_SIZE);
    _exit(exit_code);
}

static void run_replacement_writer(int worker, int worker_cpu,
                                   const char *primary_path,
                                   const char *secondary_path,
                                   int ready_fd, int go_fd,
                                   struct shared_file_race_ctrl *ctrl)
{
    int fd1 = -1, fd2 = -1;
    void *window = MAP_FAILED;
    int window_mapped = 0;
    int exit_code = 0;

    if (pin_to_cpu(worker_cpu) != 0 || (fd1 = open(primary_path, O_RDWR)) < 0 ||
        (fd2 = open(secondary_path, O_RDWR)) < 0 ||
        (window = mmap(NULL, SHARED_FILE_SIZE, PROT_NONE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0)) == MAP_FAILED) {
        fprintf(stderr, "replacement writer %d setup failed: %s\n",
                worker, strerror(errno));
        exit_code = 10 + worker;
        close_fd_if_open(&ready_fd);
        close_fd_if_open(&go_fd);
        goto cleanup;
    }
    window_mapped = 1;

    int start = worker_handshake(&ready_fd, &go_fd);
    if (start <= 0) {
        exit_code = start < 0 ? 25 + worker : 0;
        goto cleanup;
    }

    uint8_t exp_primary[SHARED_FILE_PAGES];
    uint8_t exp_secondary[SHARED_FILE_PAGES];
    memset(exp_primary, PRIMARY_SENTINEL, sizeof(exp_primary));
    memset(exp_secondary, SECONDARY_SENTINEL, sizeof(exp_secondary));

    for (unsigned iter = 0; iter < SHARED_FILE_MAX_WRITER_ITERS; ++iter) {
        if (atomic_load_explicit(&ctrl->abort_race, memory_order_acquire) != 0)
            break;
        if (iter >= SHARED_FILE_MIN_WRITER_ITERS &&
            atomic_load_explicit(&ctrl->syncers_active, memory_order_acquire) == 0)
            break;

        volatile uint8_t *p1 = mmap(window, SHARED_FILE_SIZE,
                                    PROT_READ | PROT_WRITE,
                                    MAP_SHARED | MAP_FIXED, fd1, 0);
        if (p1 != window) {
            fprintf(stderr,
                    "replacement writer %d mmap(primary) failed iter=%u: %s\n",
                    worker, iter, strerror(errno));
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            exit_code = 30 + worker;
            break;
        }
        window_mapped = 1;
        if (stamp_all_pages(p1, 0, 0, worker, iter, exp_primary,
                            "replacement primary") != 0) {
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            exit_code = 35 + worker;
            break;
        }

        if ((iter & 1u) == 0u) {
            volatile uint8_t *p2 = mmap(window, SHARED_FILE_SIZE,
                                        PROT_READ | PROT_WRITE,
                                        MAP_SHARED | MAP_FIXED, fd2, 0);
            if (p2 != window) {
                fprintf(stderr,
                        "replacement writer %d mmap(secondary) failed iter=%u: %s\n",
                        worker, iter, strerror(errno));
                atomic_store_explicit(&ctrl->abort_race, 1,
                                      memory_order_release);
                exit_code = 40 + worker;
                break;
            }
            window_mapped = 1;
            if (stamp_all_pages(p2, 1, 0, worker, iter, exp_secondary,
                                "replacement secondary") != 0) {
                atomic_store_explicit(&ctrl->abort_race, 1,
                                      memory_order_release);
                exit_code = 45 + worker;
                break;
            }
        } else {
            if (munmap(window, SHARED_FILE_SIZE) != 0) {
                fprintf(stderr,
                        "replacement writer %d munmap failed iter=%u: %s\n",
                        worker, iter, strerror(errno));
                atomic_store_explicit(&ctrl->abort_race, 1,
                                      memory_order_release);
                exit_code = 50 + worker;
                break;
            }
            window_mapped = 0;
        }
        if ((iter & 3u) == 3u)
            sched_yield();
    }

    if (exit_code == 0 &&
        atomic_load_explicit(&ctrl->abort_race, memory_order_acquire) == 0) {
        volatile uint8_t *p1 = mmap(window, SHARED_FILE_SIZE,
                                    PROT_READ | PROT_WRITE,
                                    MAP_SHARED | MAP_FIXED, fd1, 0);
        if (p1 != window) {
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            exit_code = 55 + worker;
        } else {
            window_mapped = 1;
            if (stamp_all_pages(p1, 0, 1, worker, 0, exp_primary,
                                "replacement primary") != 0) {
                atomic_store_explicit(&ctrl->abort_race, 1,
                                      memory_order_release);
                exit_code = 57 + worker;
            }
        }
    }
    if (exit_code == 0 &&
        atomic_load_explicit(&ctrl->abort_race, memory_order_acquire) == 0) {
        volatile uint8_t *p2 = mmap(window, SHARED_FILE_SIZE,
                                    PROT_READ | PROT_WRITE,
                                    MAP_SHARED | MAP_FIXED, fd2, 0);
        if (p2 != window) {
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            exit_code = 58 + worker;
        } else {
            window_mapped = 1;
            if (stamp_all_pages(p2, 1, 1, worker, 0, exp_secondary,
                                "replacement secondary") != 0) {
                atomic_store_explicit(&ctrl->abort_race, 1,
                                      memory_order_release);
                exit_code = 59 + worker;
            }
        }
    }
    atomic_fetch_sub_explicit(&ctrl->writers_active, 1, memory_order_acq_rel);

cleanup:
    if (window_mapped && munmap(window, SHARED_FILE_SIZE) != 0 &&
        exit_code == 0)
        exit_code = 80 + worker;
    close_fd_if_open(&fd1);
    close_fd_if_open(&fd2);
    munmap(ctrl, PAGE_SIZE);
    _exit(exit_code);
}

typedef void (*shared_file_writer_fn)(int worker, int worker_cpu,
                                      const char *primary_path,
                                      const char *secondary_path,
                                      int ready_fd, int go_fd,
                                      struct shared_file_race_ctrl *ctrl);

static int run_shared_file_race(const char *label, const cpu_set_t *allowed,
                                const char *primary_path,
                                const char *secondary_path,
                                shared_file_writer_fn writer_fn,
                                int num_syncers)
{
    if (num_syncers < 1 || num_syncers > SHARED_FILE_MAX_SYNCERS)
        return -1;
    int total_workers = SHARED_FILE_WRITERS + num_syncers;

    int avail_cpus[SHARED_FILE_MAX_WORKERS];
    size_t avail_count = 0;
    for (int cpu = 0; cpu < CPU_SETSIZE && avail_count < SHARED_FILE_MAX_WORKERS;
         ++cpu) {
        if (CPU_ISSET(cpu, allowed))
            avail_cpus[avail_count++] = cpu;
    }
    if (avail_count < 2 ||
        sched_setaffinity(0, sizeof(*allowed), allowed) != 0)
        return -1;

    int ready_pipe[2] = {-1, -1};
    int go_pipe[2] = {-1, -1};
    struct shared_file_race_ctrl *ctrl = MAP_FAILED;
    pid_t pids[SHARED_FILE_MAX_WORKERS] = {0};
    int forked = 0;
    int failed = 0;

    ctrl = mmap(NULL, PAGE_SIZE, PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (ctrl == MAP_FAILED) {
        perror("shared-file race control mmap");
        return -1;
    }
    atomic_store_explicit(&ctrl->writers_active, SHARED_FILE_WRITERS,
                          memory_order_relaxed);
    atomic_store_explicit(&ctrl->syncers_active, num_syncers,
                          memory_order_relaxed);
    atomic_store_explicit(&ctrl->abort_race, 0, memory_order_relaxed);

    if (pipe(ready_pipe) != 0 || pipe(go_pipe) != 0) {
        perror("shared-file race barrier pipe");
        failed = 1;
        goto cleanup;
    }

    fflush(stdout);
    fflush(stderr);
    for (int w = 0; w < total_workers; ++w) {
        pid_t pid = fork();
        if (pid < 0) {
            perror("shared-file race fork");
            failed = 1;
            break;
        }
        if (pid == 0) {
            close_fd_if_open(&ready_pipe[0]);
            close_fd_if_open(&go_pipe[1]);
            int cpu = avail_cpus[(size_t)w % avail_count];
            if (w < SHARED_FILE_WRITERS)
                writer_fn(w, cpu, primary_path, secondary_path, ready_pipe[1],
                          go_pipe[0], ctrl);
            run_shared_file_syncer(w, cpu, primary_path, ready_pipe[1],
                                   go_pipe[0], ctrl);
        }
        pids[forked++] = pid;
    }

    close_fd_if_open(&ready_pipe[1]);
    close_fd_if_open(&go_pipe[0]);
    if (failed) {
        atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
        close_fd_if_open(&go_pipe[1]);
        if (forked > 0)
            (void)read_pipe_tokens(ready_pipe[0], forked, 'R');
        close_fd_if_open(&ready_pipe[0]);
    } else {
        int ready = read_pipe_tokens(ready_pipe[0], forked, 'R');
        close_fd_if_open(&ready_pipe[0]);
        if (ready != forked ||
            write_pipe_tokens(go_pipe[1], 'G', forked) != 0) {
            fprintf(stderr, "%s: barrier startup failed (%d/%d ready)\n", label,
                    ready, forked);
            failed = 1;
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
        }
        close_fd_if_open(&go_pipe[1]);
    }

    for (int remaining = forked; remaining > 0;) {
        int status = 0;
        pid_t reaped = waitpid(-1, &status, 0);
        if (reaped < 0) {
            if (errno == EINTR)
                continue;
            perror("shared-file race waitpid");
            failed = 1;
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
            break;
        }
        int idx = -1;
        for (int w = 0; w < forked; ++w) {
            if (pids[w] == reaped) {
                pids[w] = 0;
                idx = w;
                --remaining;
                break;
            }
        }
        if (idx < 0) {
            fprintf(stderr, "%s: unexpected child pid %ld (status=0x%x)\n",
                    label, (long)reaped, status);
            failed = 1;
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
        } else if (WIFSIGNALED(status)) {
            fprintf(stderr, "%s: worker %d killed by signal %d\n", label, idx,
                    WTERMSIG(status));
            failed = 1;
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
        } else if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            fprintf(stderr, "%s: worker %d exited with code %d\n", label, idx,
                    WIFEXITED(status) ? WEXITSTATUS(status) : -1);
            failed = 1;
            atomic_store_explicit(&ctrl->abort_race, 1, memory_order_release);
        }
    }

    if (!failed) {
        unsigned completed = 0, concurrent = 0, retries = 0, exhausted = 0;
        for (int i = 0; i < num_syncers; ++i) {
            unsigned c = atomic_load_explicit(&ctrl->sync_stats[i].completed,
                                              memory_order_acquire);
            if (c < SHARED_FILE_MIN_WORKER_SYNC_COMPLETIONS)
                failed = 1;
            completed += c;
            concurrent += atomic_load_explicit(&ctrl->sync_stats[i].concurrent,
                                               memory_order_acquire);
            retries += atomic_load_explicit(&ctrl->sync_stats[i].ebusy_retries,
                                            memory_order_acquire);
            exhausted += atomic_load_explicit(
                &ctrl->sync_stats[i].ebusy_exhausted, memory_order_acquire);
        }
        if (failed || completed < SHARED_FILE_MIN_TOTAL_SYNC_COMPLETIONS ||
            concurrent < SHARED_FILE_MIN_CONCURRENT_SYNC_COMPLETIONS) {
            fprintf(stderr,
                    "%s: insufficient concurrent fdatasync progress (completed=%u concurrent=%u ebusy_retries=%u ebusy_exhausted=%u)\n",
                    label, completed, concurrent, retries, exhausted);
            failed = 1;
        } else {
            printf("SYNC: %s completed=%u concurrent=%u ebusy_retries=%u ebusy_exhausted=%u\n",
                   label, completed, concurrent, retries, exhausted);
        }
    }

cleanup:
    close_fd_if_open(&ready_pipe[0]);
    close_fd_if_open(&ready_pipe[1]);
    close_fd_if_open(&go_pipe[0]);
    close_fd_if_open(&go_pipe[1]);
    if (ctrl != MAP_FAILED && munmap(ctrl, PAGE_SIZE) != 0)
        failed = 1;
    return failed ? -1 : 0;
}

static int verify_shared_file_contents(const char *label, const char *path,
                                       int is_secondary,
                                       int active_lane_writers)
{
    uint8_t sentinel = is_secondary ? SECONDARY_SENTINEL : PRIMARY_SENTINEL;
    int fd = -1;
    uint8_t *vmap = MAP_FAILED;
    uint8_t *buf = NULL;
    int ok = 0;

    if ((fd = open(path, O_RDWR)) < 0 ||
        (vmap = mmap(NULL, SHARED_FILE_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED,
                     fd, 0)) == MAP_FAILED ||
        (buf = malloc(SHARED_FILE_SIZE)) == NULL) {
        perror("verify shared file setup");
        goto cleanup;
    }
    if (msync(vmap, SHARED_FILE_SIZE, MS_SYNC) != 0 || fdatasync(fd) != 0 ||
        rw_full(fd, buf, SHARED_FILE_SIZE, 0, 0) != 0) {
        perror("verify shared file sync/pread");
        goto cleanup;
    }

    ok = 1;
    for (unsigned p = 0; p < SHARED_FILE_PAGES && ok; ++p) {
        size_t base = (size_t)p * PAGE_SIZE;
        for (size_t off = 0; off < PAGE_SIZE; ++off) {
            uint8_t exp = sentinel;
            if (off == SHARED_FILE_TAG_OFF) {
                exp = shared_file_page_tag(is_secondary, p);
            } else if ((off % SHARED_FILE_LANE_STRIDE) == 0 &&
                       off >= SHARED_FILE_LANE_STRIDE &&
                       off <= (size_t)SHARED_FILE_MAX_WORKERS *
                                  SHARED_FILE_LANE_STRIDE) {
                int w = (int)(off / SHARED_FILE_LANE_STRIDE) - 1;
                if (w < active_lane_writers)
                    exp = shared_file_stamp(is_secondary, 1, w, 0, p);
            }
            if (vmap[base + off] != exp || buf[base + off] != exp) {
                fprintf(stderr,
                        "%s: content mismatch page=%u off=%zu exp=0x%02x mmap=0x%02x pread=0x%02x\n",
                        label, p, off, (unsigned)exp,
                        (unsigned)vmap[base + off], (unsigned)buf[base + off]);
                ok = 0;
                break;
            }
        }
    }

cleanup:
    free(buf);
    if (vmap != MAP_FAILED && munmap(vmap, SHARED_FILE_SIZE) != 0)
        ok = 0;
    if (fd >= 0 && close(fd) != 0)
        ok = 0;
    return ok ? 0 : -1;
}

// Concurrent userspace integration check for shared file write faults,
// partial unmap/remap, and fdatasync writeback. This verifies concurrent
// writeback progress and userspace mmap/pread consistency rather than
// deterministic race reproduction or power-loss media durability.
static int shared_file_fault_writeback(const cpu_set_t *allowed)
{
    char path[] = "/var/tmp/mm-shared-wb-XXXXXX";
    int failed = 0;

    if (ensure_var_tmp() != 0 || create_backing_file(path, 0) != 0) {
        perror("create shared writeback test file");
        return -1;
    }
    if (run_shared_file_race("shared-file fault writeback", allowed, path, NULL,
                             run_fault_writeback_writer, 1) != 0 ||
        verify_shared_file_contents("shared-file fault writeback", path, 0,
                                    SHARED_FILE_WRITERS + 1) != 0)
        failed = 1;
    if (unlink(path) != 0) {
        perror("unlink shared writeback test file");
        failed = 1;
    }
    return failed ? -1 : 0;
}

// Concurrent userspace integration check for MAP_FIXED cross-file mapping
// replacement and munmap teardown alongside fdatasync. Per-file page tags,
// disjoint value domains, and untouched sentinel lanes catch wrong mappings
// or cross-file content contamination.
static int shared_file_replacement_writeback(const cpu_set_t *allowed)
{
    char primary_path[] = "/var/tmp/mm-replace-primary-XXXXXX";
    char secondary_path[] = "/var/tmp/mm-replace-secondary-XXXXXX";
    int secondary_created = 0;
    int failed = 0;

    if (ensure_var_tmp() != 0 || create_backing_file(primary_path, 0) != 0) {
        perror("create primary replacement test file");
        return -1;
    }
    if (create_backing_file(secondary_path, 1) != 0) {
        perror("create secondary replacement test file");
        failed = 1;
        goto cleanup;
    }
    secondary_created = 1;

    if (run_shared_file_race("shared-file mapping replacement", allowed,
                             primary_path, secondary_path,
                             run_replacement_writer,
                             SHARED_FILE_MAX_SYNCERS) != 0 ||
        verify_shared_file_contents("shared-file replacement primary",
                                    primary_path, 0,
                                    SHARED_FILE_MAX_WORKERS) != 0 ||
        verify_shared_file_contents("shared-file replacement secondary",
                                    secondary_path, 1,
                                    SHARED_FILE_WRITERS) != 0)
        failed = 1;

cleanup:
    if (unlink(primary_path) != 0) {
        perror("unlink primary replacement test file");
        failed = 1;
    }
    if (secondary_created && unlink(secondary_path) != 0) {
        perror("unlink secondary replacement test file");
        failed = 1;
    }
    return failed ? -1 : 0;
}

int main(void)
{
    cpu_set_t allowed;
    if (sched_getaffinity(0, sizeof(allowed), &allowed) != 0) {
        perror("sched_getaffinity");
        return 1;
    }

    int cpus[2] = {-1, -1};
    for (int cpu = 0; cpu < CPU_SETSIZE && cpus[1] < 0; ++cpu) {
        if (!CPU_ISSET(cpu, &allowed))
            continue;
        if (cpus[0] < 0)
            cpus[0] = cpu;
        else
            cpus[1] = cpu;
    }
    if (cpus[1] < 0) {
        fprintf(stderr, "mm-transition-safety requires at least two CPUs\n");
        return 1;
    }

    printf("=== mm-transition-safety ===\n");
    if (exited_file_mapping_sync(cpus[0], &allowed) != 0) {
        perror("FAIL: exited file mapping synchronization");
        return 1;
    }
    printf("PASS: exited file mapping synchronizes without another user MM\n");
    if (shared_mm_permission_transition(cpus[0], cpus[1]) != 0) {
        fprintf(stderr, "FAIL: shared-mm permission transition\n");
        return 1;
    }
    printf("PASS: shared mm protect/block/wake/yield transition\n");

    if (fixed_replacement_clears_nonpresent_leaf() != 0) {
        perror("FAIL: MAP_FIXED non-present leaf replacement");
        return 1;
    }
    printf("PASS: MAP_FIXED clears occupied non-present leaves\n");

    for (size_t index = 0; index < 2; ++index) {
        if (cow_kernel_copy_on_cpu(cpus[index]) != 0) {
            fprintf(stderr, "FAIL: COW kernel-copy on CPU %d\n", cpus[index]);
            return 1;
        }
        printf("PASS: COW kernel-copy on CPU %d\n", cpus[index]);
    }

    if (private_discard_refault() != 0) {
        fprintf(stderr, "FAIL: private COW discard and refault\n");
        return 1;
    }
    printf("PASS: private COW discard and refault\n");

    if (shared_file_fault_writeback(&allowed) != 0) {
        fprintf(stderr, "FAIL: shared file fault and writeback consistency\n");
        return 1;
    }
    printf("PASS: shared file fault and writeback consistency\n");

    if (shared_file_replacement_writeback(&allowed) != 0) {
        fprintf(stderr,
                "FAIL: shared file mapping replacement and writeback consistency\n");
        return 1;
    }
    printf("PASS: shared file mapping replacement and writeback consistency\n");
    printf("ALL TESTS PASSED\n");
    return 0;
}
