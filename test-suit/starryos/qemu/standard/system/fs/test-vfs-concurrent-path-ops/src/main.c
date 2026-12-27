#define _GNU_SOURCE
#include "starry_test_rounds.h"
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

/*
 * Regression test for concurrent VFS path operations across multiple CPUs.
 *
 * Ordinary POSIX path syscalls (openat(O_CREAT), mkdirat, unlinkat, fstatat)
 * must never fail with EAGAIN (EWOULDBLOCK) merely because unrelated threads
 * mutate other directories in the same VFS domain, nor during benign same-slot
 * O_CREAT / unlink races.
 */

#define NUM_THREADS 4
#define ISOLATED_ITERS STARRY_TEST_ROUNDS(8, 200)
#define SHARED_ITERS STARRY_TEST_ROUNDS(4, 100)

struct phase_state {
    const char *label;
    const char *base_dir;
    _Atomic int ready_count;
    _Atomic int start_gate; /* 0 = wait, 1 = go, -1 = abort */
    _Atomic int eagain_errors;
    _Atomic int other_errors;
    _Atomic int printed_errors;
};

struct worker_arg {
    int tid;
    struct phase_state *state;
};

static const char *errno_name(int err)
{
    switch (err) {
    case EAGAIN:
        return "EAGAIN";
    case ENOENT:
        return "ENOENT";
    case EEXIST:
        return "EEXIST";
    case EISDIR:
        return "EISDIR";
    case ENOTDIR:
        return "ENOTDIR";
    case EACCES:
        return "EACCES";
    case EINVAL:
        return "EINVAL";
    default:
        return "ERR";
    }
}

static void record_error(struct phase_state *st, int tid, int iter,
                         const char *op, int err)
{
    if (err == EAGAIN || err == EWOULDBLOCK) {
        atomic_fetch_add_explicit(&st->eagain_errors, 1, memory_order_relaxed);
    } else {
        atomic_fetch_add_explicit(&st->other_errors, 1, memory_order_relaxed);
    }
    int n = atomic_fetch_add_explicit(&st->printed_errors, 1, memory_order_relaxed);
    if (n < 16) {
        printf("  FAIL | %s | tid=%d iter=%d op=%s errno=%d (%s)\n",
               st->label, tid, iter, op, err, errno_name(err));
        fflush(stdout);
    }
}

static int wait_start_gate(struct phase_state *st)
{
    atomic_fetch_add_explicit(&st->ready_count, 1, memory_order_release);
    int gate;
    while ((gate = atomic_load_explicit(&st->start_gate, memory_order_acquire)) == 0) {
        sched_yield();
    }
    return gate > 0 ? 0 : -1;
}

static int raw_openat(int dirfd, const char *path, int flags, mode_t mode)
{
    return (int)syscall(SYS_openat, dirfd, path, flags, mode);
}

static int raw_mkdirat(int dirfd, const char *path, mode_t mode)
{
    return (int)syscall(SYS_mkdirat, dirfd, path, mode);
}

static int raw_unlinkat(int dirfd, const char *path, int flags)
{
    return (int)syscall(SYS_unlinkat, dirfd, path, flags);
}

static int raw_stat_is_reg(const char *path, int *is_reg_out)
{
#ifdef SYS_newfstatat
    struct stat st;
    if (syscall(SYS_newfstatat, AT_FDCWD, path, &st, 0) != 0)
        return -1;
    *is_reg_out = S_ISREG(st.st_mode) ? 1 : 0;
    return 0;
#else
    struct statx stx;
    memset(&stx, 0, sizeof(stx));
    if (syscall(SYS_statx, AT_FDCWD, path, 0, STATX_TYPE | STATX_MODE, &stx) != 0)
        return -1;
    *is_reg_out = S_ISREG(stx.stx_mode) ? 1 : 0;
    return 0;
#endif
}

static void *isolated_worker(void *arg)
{
    struct worker_arg *wa = (struct worker_arg *)arg;
    struct phase_state *st = wa->state;
    char tdir[256];
    char subdir[320];
    char fpath[384];

    snprintf(tdir, sizeof(tdir), "%s/t%d", st->base_dir, wa->tid);
    if (raw_mkdirat(AT_FDCWD, tdir, 0755) != 0) {
        record_error(st, wa->tid, -1, "setup_mkdir", errno);
        (void)wait_start_gate(st);
        return NULL;
    }

    if (wait_start_gate(st) != 0) {
        (void)raw_unlinkat(AT_FDCWD, tdir, AT_REMOVEDIR);
        return NULL;
    }

    for (int i = 0; i < ISOLATED_ITERS; i++) {
        snprintf(subdir, sizeof(subdir), "%s/d%d", tdir, i);
        snprintf(fpath, sizeof(fpath), "%s/f%d", subdir, i);

        if (raw_mkdirat(AT_FDCWD, subdir, 0755) != 0) {
            record_error(st, wa->tid, i, "mkdirat", errno);
            continue;
        }

        int fd = raw_openat(AT_FDCWD, fpath,
                            O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
        if (fd < 0) {
            record_error(st, wa->tid, i, "openat(O_CREAT)", errno);
            (void)raw_unlinkat(AT_FDCWD, subdir, AT_REMOVEDIR);
            continue;
        }
        close(fd);

        int is_reg = 0;
        if (raw_stat_is_reg(fpath, &is_reg) != 0) {
            record_error(st, wa->tid, i, "fstatat", errno);
        } else if (!is_reg) {
            record_error(st, wa->tid, i, "fstatat(mode)", EINVAL);
        }

        int rfd = raw_openat(AT_FDCWD, fpath, O_RDONLY | O_CLOEXEC, 0);
        if (rfd < 0) {
            record_error(st, wa->tid, i, "openat(O_RDONLY)", errno);
        } else {
            close(rfd);
        }

        if (raw_unlinkat(AT_FDCWD, fpath, 0) != 0) {
            record_error(st, wa->tid, i, "unlinkat(file)", errno);
        }

        if (raw_unlinkat(AT_FDCWD, subdir, AT_REMOVEDIR) != 0) {
            record_error(st, wa->tid, i, "unlinkat(AT_REMOVEDIR)", errno);
        }
    }

    if (raw_unlinkat(AT_FDCWD, tdir, AT_REMOVEDIR) != 0) {
        record_error(st, wa->tid, -1, "cleanup_rmdir", errno);
    }
    return NULL;
}

static void *shared_slot_worker(void *arg)
{
    struct worker_arg *wa = (struct worker_arg *)arg;
    struct phase_state *st = wa->state;
    char fpath[320];

    snprintf(fpath, sizeof(fpath), "%s/shared_slot", st->base_dir);
    if (wait_start_gate(st) != 0) {
        return NULL;
    }

    for (int i = 0; i < SHARED_ITERS; i++) {
        int fd = raw_openat(AT_FDCWD, fpath,
                            O_CREAT | O_WRONLY | O_CLOEXEC, 0644);
        if (fd < 0) {
            record_error(st, wa->tid, i, "shared_openat(O_CREAT)", errno);
            continue;
        }
        close(fd);

        if (raw_unlinkat(AT_FDCWD, fpath, 0) != 0 && errno != ENOENT) {
            record_error(st, wa->tid, i, "shared_unlinkat", errno);
        }
    }

    return NULL;
}

static int run_phase(const char *label, const char *base_dir,
                     void *(*worker_fn)(void *))
{
    struct phase_state st;
    st.label = label;
    st.base_dir = base_dir;
    atomic_init(&st.ready_count, 0);
    atomic_init(&st.start_gate, 0);
    atomic_init(&st.eagain_errors, 0);
    atomic_init(&st.other_errors, 0);
    atomic_init(&st.printed_errors, 0);

    pthread_t threads[NUM_THREADS];
    struct worker_arg args[NUM_THREADS];
    int created = 0;
    int create_failed = 0;
    for (int t = 0; t < NUM_THREADS; t++) {
        args[t].tid = t;
        args[t].state = &st;
        int rc = pthread_create(&threads[t], NULL, worker_fn, &args[t]);
        if (rc != 0) {
            printf("FAIL | %s | pthread_create(%d) rc=%d\n", label, t, rc);
            create_failed = 1;
            break;
        }
        created++;
    }

    if (create_failed) {
        atomic_store_explicit(&st.start_gate, -1, memory_order_release);
        for (int t = 0; t < created; t++) {
            pthread_join(threads[t], NULL);
        }
        return 1;
    }

    while (atomic_load_explicit(&st.ready_count, memory_order_acquire) < NUM_THREADS) {
        sched_yield();
    }
    atomic_store_explicit(&st.start_gate, 1, memory_order_release);

    for (int t = 0; t < created; t++) {
        pthread_join(threads[t], NULL);
    }

    int eagain = atomic_load(&st.eagain_errors);
    int other = atomic_load(&st.other_errors);
    printf("PHASE %-26s | eagain=%d other=%d\n", label, eagain, other);
    fflush(stdout);
    return (eagain == 0 && other == 0) ? 0 : 1;
}

static int run_fs_suite(const char *fs_name, const char *root_dir)
{
    char base_dir[256];
    char shared_file[320];
    snprintf(base_dir, sizeof(base_dir), "%s/vfs_concurrent_path_ops_%ld",
             root_dir, (long)getpid());
    snprintf(shared_file, sizeof(shared_file), "%s/shared_slot", base_dir);

    if (raw_mkdirat(AT_FDCWD, base_dir, 0755) != 0) {
        printf("FAIL | %s | mkdir(%s) errno=%d (%s)\n",
               fs_name, base_dir, errno, strerror(errno));
        return 1;
    }

    char label_iso[64];
    char label_shared[64];
    snprintf(label_iso, sizeof(label_iso), "%s-isolated-4x%d", fs_name, ISOLATED_ITERS);
    snprintf(label_shared, sizeof(label_shared), "%s-shared-slot-4x%d", fs_name, SHARED_ITERS);

    int rc = 0;
    rc |= run_phase(label_iso, base_dir, isolated_worker);
    rc |= run_phase(label_shared, base_dir, shared_slot_worker);

    (void)raw_unlinkat(AT_FDCWD, shared_file, 0);
    if (raw_unlinkat(AT_FDCWD, base_dir, AT_REMOVEDIR) != 0 && rc == 0) {
        printf("FAIL | %s | cleanup rmdir(%s) errno=%d (%s)\n",
               fs_name, base_dir, errno, strerror(errno));
        rc = 1;
    }
    return rc;
}

int main(void)
{
    printf("=== test-vfs-concurrent-path-ops ===\n");
    fflush(stdout);

    int rc = 0;
    rc |= run_fs_suite("tmpfs", "/tmp");
    rc |= run_fs_suite("ext4", "/var/tmp");

    if (rc == 0) {
        printf("PASS: test-vfs-concurrent-path-ops\n");
    } else {
        printf("FAIL: test-vfs-concurrent-path-ops\n");
    }
    fflush(stdout);
    return rc;
}
