// test-tty-vmin-vtime: non-canonical termios read timing (VMIN / VTIME).
//
// Regression test for os/StarryOS/kernel/src/pseudofs/dev/tty/terminal/ldisc.rs.
// The non-canonical branch used to hit todo!() whenever VTIME was non-zero, so
// a program that put a terminal in raw mode with a read timeout panicked the
// kernel.  The VMIN-only branch also blocked forever when the caller's buffer
// was smaller than VMIN, even though Linux returns as soon as the user buffer
// is full.
//
// Expected Linux semantics:
//   count=0         return 0 immediately, regardless of VMIN/VTIME
//   VMIN=0 VTIME=0  return immediately with whatever is available (0 if none)
//   VMIN=0 VTIME>0  timer starts at the call; return at the first byte, or 0
//                   when the timer expires
//   VMIN>0 VTIME=0  block until min(VMIN, count) bytes are available
//   VMIN>0 VTIME>0  block until the first byte, then a VTIME timer starts;
//                   each new byte restarts that inter-byte timer.  Return
//                   when min(VMIN, count) bytes are available or the timer
//                   expires.  No timer runs before the first byte, so an idle
//                   read blocks.
//
// The test drives the slave side of a pty pair, so it does not depend on the
// serial console carrying extra input.  The suite is expected to fail on the
// unmodified kernel (the first VTIME > 0 case panics it); that run is the
// evidence that the implementation below is real.
//
// Output is line oriented so the serial runner can score it:
//   test-tty-vmin-vtime: PASS <name>
//   test-tty-vmin-vtime: FAIL <name> (<detail>)
//   test-tty-vmin-vtime: PASS|FAIL (<n> failed)

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <poll.h>
#include <pthread.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static int failed;
static int master_fd = -1;
static int slave_fd = -1;
static volatile sig_atomic_t alarm_fired;

static void check(const char *name, int ok, const char *detail)
{
    if (ok) {
        printf("test-tty-vmin-vtime: PASS %s\n", name);
    } else {
        printf("test-tty-vmin-vtime: FAIL %s (%s)\n", name, detail);
        failed++;
    }
    fflush(stdout);
}

static void on_alarm(int sig)
{
    (void)sig;
    alarm_fired = 1;
}

static long elapsed_ms(const struct timespec *a, const struct timespec *b)
{
    return (b->tv_sec - a->tv_sec) * 1000L + (b->tv_nsec - a->tv_nsec) / 1000000L;
}

static int set_cc(unsigned char vmin, unsigned char vtime)
{
    struct termios t;
    if (tcgetattr(slave_fd, &t) != 0)
        return -1;
    cfmakeraw(&t);
    t.c_cc[VMIN] = vmin;
    t.c_cc[VTIME] = vtime;
    return tcsetattr(slave_fd, TCSANOW, &t);
}

// Switch to canonical input while keeping the other raw-mode flags.  Used to
// change the mode while a read is already blocked.
static int set_canonical(void)
{
    struct termios t;
    if (tcgetattr(slave_fd, &t) != 0)
        return -1;
    t.c_lflag |= ICANON;
    t.c_cc[VMIN] = 1;
    t.c_cc[VTIME] = 0;
    return tcsetattr(slave_fd, TCSANOW, &t);
}

// Drain input without blocking: VMIN=0 VTIME=0 returns whatever is there.
static void drain(void)
{
    char buf[256];
    if (set_cc(0, 0) != 0)
        return;
    while (read(slave_fd, buf, sizeof buf) > 0) {
    }
}

struct write_plan {
    int delay_ms;
    char byte;
};

// Child writes one byte per plan entry to the pty master (i.e. into the slave
// input queue).  The child exits after the last write.
static pid_t spawn_writer(const struct write_plan *plan, int n)
{
    pid_t pid = fork();
    if (pid == 0) {
        for (int i = 0; i < n; i++) {
            usleep((useconds_t)plan[i].delay_ms * 1000);
            if (write(master_fd, &plan[i].byte, 1) != 1)
                _exit(2);
        }
        _exit(0);
    }
    return pid;
}

// Child writes one byte per plan entry to the pty slave (i.e. into the
// master's input queue). The child exits after the last write.
static pid_t spawn_slave_writer(const struct write_plan *plan, int n)
{
    pid_t pid = fork();
    if (pid == 0) {
        for (int i = 0; i < n; i++) {
            usleep((useconds_t)plan[i].delay_ms * 1000);
            if (write(slave_fd, &plan[i].byte, 1) != 1)
                _exit(2);
        }
        _exit(0);
    }
    return pid;
}

static void reap(pid_t pid)
{
    if (pid > 0) {
        kill(pid, SIGKILL);
        waitpid(pid, NULL, 0);
    }
}

// Read with a watchdog.  Returns the read() result, fills *elapsed and sets
// *interrupted when the alarm fired first (read returned EINTR or was still
// blocked when the handler ran).  The payload is copied to out.
static ssize_t timed_read(int count, char *out, long *elapsed, int *interrupted)
{
    struct sigaction sa;
    struct timespec t0, t1;

    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    sigaction(SIGALRM, &sa, NULL); // no SA_RESTART: read must return EINTR
    alarm_fired = 0;
    alarm(3);

    clock_gettime(CLOCK_MONOTONIC, &t0);
    ssize_t ret = read(slave_fd, out, (size_t)count);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    alarm(0);

    *elapsed = elapsed_ms(&t0, &t1);
    *interrupted = alarm_fired;
    return ret;
}

// readv twin of timed_read, for iovec reads.
static ssize_t timed_readv(const struct iovec *iov, int iovcnt, long *elapsed,
                           int *interrupted)
{
    struct sigaction sa;
    struct timespec t0, t1;

    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    sigaction(SIGALRM, &sa, NULL); // no SA_RESTART: read must return EINTR
    alarm_fired = 0;
    alarm(3);

    clock_gettime(CLOCK_MONOTONIC, &t0);
    ssize_t ret = readv(slave_fd, iov, iovcnt);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    alarm(0);

    *elapsed = elapsed_ms(&t0, &t1);
    *interrupted = alarm_fired;
    return ret;
}

// pread twin of timed_read: same watchdog, positioned read.  Linux clears
// FMODE_PREAD in nonseekable_open, which tty_open calls, so a tty must reject
// the call with ESPIPE without consuming input; the helper reports the call's
// errno for that assertion.
static ssize_t timed_pread(char *out, size_t len, off_t offset, long *elapsed,
                           int *interrupted, int *err)
{
    struct sigaction sa;
    struct timespec t0, t1;

    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    sigaction(SIGALRM, &sa, NULL); // no SA_RESTART: read must return EINTR
    alarm_fired = 0;
    alarm(3);

    clock_gettime(CLOCK_MONOTONIC, &t0);
    ssize_t ret = pread(slave_fd, out, len, offset);
    *err = errno;
    clock_gettime(CLOCK_MONOTONIC, &t1);
    alarm(0);

    *elapsed = elapsed_ms(&t0, &t1);
    *interrupted = alarm_fired;
    return ret;
}

// preadv2 twin of timed_pread, for vector reads with an explicit offset.
// offset -1 reads at the current file position like readv; any other offset
// is a positioned read.  Invoked through syscall so the guest libc does not
// have to export preadv2.
static ssize_t timed_preadv(const struct iovec *iov, int iovcnt, off_t offset,
                            long *elapsed, int *interrupted, int *err)
{
    struct sigaction sa;
    struct timespec t0, t1;

    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    sigaction(SIGALRM, &sa, NULL); // no SA_RESTART: read must return EINTR
    alarm_fired = 0;
    alarm(3);

    clock_gettime(CLOCK_MONOTONIC, &t0);
    // The raw preadv2 ABI takes the offset as a lo/hi pair plus flags,
    // matching the alsa-pcm suite's call shape.
    ssize_t ret = syscall(SYS_preadv2, slave_fd, iov, iovcnt, offset, 0L, 0U);
    *err = errno;
    clock_gettime(CLOCK_MONOTONIC, &t1);
    alarm(0);

    *elapsed = elapsed_ms(&t0, &t1);
    *interrupted = alarm_fired;
    return ret;
}

static void report(const char *name, int ok, ssize_t ret, int interrupted,
                   long elapsed)
{
    char detail[192];
    snprintf(detail, sizeof detail, "ret=%zd interrupted=%d elapsed=%ldms",
             ret, interrupted, elapsed);
    check(name, ok, detail);
}

// Drainer for the big-write regression: collects what reaches the master
// while the writer thread submits a >4 KiB buffer, then idles out after 500ms
// of silence. The pty ring is 4 KiB and its backpressure arrives with #3317,
// so "everything delivered" is not asserted here — only the submission count
// and the integrity of the delivered prefix.
struct big_write_drain {
    int fd;
    char *buf;
    size_t cap;
    size_t got;
};

static void *big_write_drainer(void *arg)
{
    struct big_write_drain *d = arg;
    for (;;) {
        struct pollfd pfd = {.fd = d->fd, .events = POLLIN, .revents = 0};
        int pr = poll(&pfd, 1, 500);
        if (pr <= 0)
            break;
        ssize_t r = read(d->fd, d->buf + d->got, d->cap - d->got);
        if (r <= 0)
            break;
        d->got += (size_t)r;
        if (d->got >= d->cap)
            break;
    }
    return NULL;
}

// Minimal io_uring ABI for the positioned-read regression.  Linux dispatches
// IORING_OP_READ/READV through the file's read_iter with no FMODE_PREAD gate
// (fs/io_uring/rw.c), unlike the synchronous pread64/preadv syscalls.
// <sys/syscall.h> is expected to define SYS_io_uring_*; the fallback numbers
// are identical on x86_64 and asm-generic (aarch64, riscv64, loongarch64).
#ifndef SYS_io_uring_setup
#define SYS_io_uring_setup 425
#endif
#ifndef SYS_io_uring_enter
#define SYS_io_uring_enter 426
#endif
#define URING_OP_READV 1
#define URING_OP_READ 22
#define URING_ENTER_GETEVENTS 1
#define URING_OFF_SQ_RING 0ULL
#define URING_OFF_CQ_RING 0x8000000ULL
#define URING_OFF_SQES 0x10000000ULL

struct uring_sqe {
    uint8_t opcode;
    uint8_t flags;
    uint16_t ioprio;
    int32_t fd;
    uint64_t off;
    uint64_t addr;
    uint32_t len;
    uint32_t rw_flags;
    uint64_t user_data;
    uint16_t buf_index;
    uint16_t personality;
    int32_t splice_fd_in;
    uint64_t addr3;
    uint64_t pad2;
};

struct uring_cqe {
    uint64_t user_data;
    int32_t res;
    uint32_t flags;
};

struct uring_sq_off {
    uint32_t head, tail, ring_mask, ring_entries, flags, dropped, array, resv1;
    uint64_t user_addr;
};

struct uring_cq_off {
    uint32_t head, tail, ring_mask, ring_entries, overflow, cqes, flags, resv1;
    uint64_t user_addr;
};

struct uring_params {
    uint32_t sq_entries, cq_entries, flags, sq_thread_cpu, sq_thread_idle,
        features, wq_fd, resv[3];
    struct uring_sq_off sq_off;
    struct uring_cq_off cq_off;
};

struct uring {
    int fd;
    struct uring_params p;
    void *sq;
    void *cq;
    struct uring_sqe *sqes;
};

static int uring_open(struct uring *r)
{
    memset(r, 0, sizeof *r);
    r->fd = (int)syscall(SYS_io_uring_setup, 8, &r->p);
    if (r->fd < 0)
        return -1;
    size_t sq_sz = r->p.sq_off.array + r->p.sq_entries * sizeof(unsigned);
    size_t cq_sz = r->p.cq_off.cqes + r->p.cq_entries * sizeof(struct uring_cqe);
    r->sq = mmap(NULL, sq_sz, PROT_READ | PROT_WRITE, MAP_SHARED, r->fd,
                 URING_OFF_SQ_RING);
    r->cq = mmap(NULL, cq_sz, PROT_READ | PROT_WRITE, MAP_SHARED, r->fd,
                 URING_OFF_CQ_RING);
    r->sqes = mmap(NULL, r->p.sq_entries * sizeof(struct uring_sqe),
                   PROT_READ | PROT_WRITE, MAP_SHARED, r->fd, URING_OFF_SQES);
    if (r->sq == MAP_FAILED || r->cq == MAP_FAILED || r->sqes == MAP_FAILED)
        return -1;
    return 0;
}

// Submits one read SQE (buffer or single iovec) and returns the CQE result:
// a negative errno value or the delivered byte count.
static long uring_submit_read(struct uring *r, int opcode, int fd, off_t offset,
                              void *addr, size_t len, struct iovec *iov)
{
    uint32_t mask =
        *(volatile uint32_t *)((char *)r->sq + r->p.sq_off.ring_mask);
    uint32_t tail = *(volatile uint32_t *)((char *)r->sq + r->p.sq_off.tail);
    uint32_t idx = tail & mask;
    uint32_t *array = (uint32_t *)((char *)r->sq + r->p.sq_off.array);
    array[idx] = idx;
    struct uring_sqe *sqe = &r->sqes[idx];
    memset(sqe, 0, sizeof *sqe);
    sqe->opcode = (uint8_t)opcode;
    sqe->fd = fd;
    sqe->off = (uint64_t)offset;
    if (opcode == URING_OP_READV) {
        sqe->addr = (uint64_t)(uintptr_t)iov;
        sqe->len = 1;
    } else {
        sqe->addr = (uint64_t)(uintptr_t)addr;
        sqe->len = (uint32_t)len;
    }
    sqe->user_data = 0x51;
    *(volatile uint32_t *)((char *)r->sq + r->p.sq_off.tail) = tail + 1;
    long sub = syscall(SYS_io_uring_enter, r->fd, 1, 1, URING_ENTER_GETEVENTS,
                       NULL, 0);
    if (sub < 0)
        return sub;
    uint32_t cmask =
        *(volatile uint32_t *)((char *)r->cq + r->p.cq_off.ring_mask);
    uint32_t chead = *(volatile uint32_t *)((char *)r->cq + r->p.cq_off.head);
    struct uring_cqe *cqe =
        (struct uring_cqe *)((char *)r->cq + r->p.cq_off.cqes) + (chead & cmask);
    long res = cqe->res;
    *(volatile uint32_t *)((char *)r->cq + r->p.cq_off.head) = chead + 1;
    return res;
}

// Legacy AIO (io_submit) ABI. Starry executes tty requests through the same
// line discipline as read(2), so these cases must observe VMIN/VTIME too.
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

#define IOCB_CMD_PREAD 0

static long aio_setup(aio_context_t *ctx)
{
    return syscall(SYS_io_setup, 8, ctx);
}

static long aio_submit_read(aio_context_t ctx, struct iocb *cb, int fd,
                            char *buf, size_t len, uint64_t data)
{
    memset(cb, 0, sizeof *cb);
    cb->aio_data = data;
    cb->aio_lio_opcode = IOCB_CMD_PREAD;
    cb->aio_fildes = (uint32_t)fd;
    cb->aio_buf = (uint64_t)(uintptr_t)buf;
    cb->aio_nbytes = (uint64_t)len;
    cb->aio_offset = 0;
    struct iocb *list[1] = {cb};
    return syscall(SYS_io_submit, ctx, 1, list);
}

// Wait for one completion, bounded so a lost wakeup fails the case instead of
// hanging the whole grouped suite.
static long aio_wait_one(aio_context_t ctx, struct io_event *event)
{
    struct timespec timeout = {5, 0};
    memset(event, 0, sizeof *event);
    return syscall(SYS_io_getevents, ctx, 1, 1, event, &timeout);
}

// --- concurrent short-copy pushback vs TCIFLUSH -------------------------
//
// The reader thread's short copy leaves an un-delivered suffix that the
// kernel returns to the tty input queue; the flusher thread discards queued
// input with TCIFLUSH.  Linux never revives flushed bytes (n_tty consumes
// under termios_rwsem), so whenever the flush returns before the read
// returns, none of that batch may be readable afterwards: the only way bytes
// survive is a stale pushback landing after the flush already emptied the
// queue.

#define FLUSH_RACE_ATTEMPTS 100

static pthread_barrier_t race_start;
static pthread_barrier_t race_done;
static char *race_area; // two pages; the second is PROT_NONE
static long race_page;
static volatile sig_atomic_t race_flush_done;
static int race_read_ret[FLUSH_RACE_ATTEMPTS];
static int race_flush_ret[FLUSH_RACE_ATTEMPTS];
static int race_flush_first[FLUSH_RACE_ATTEMPTS];

static void *flush_race_reader(void *arg)
{
    (void)arg;
    for (int i = 0; i < FLUSH_RACE_ATTEMPTS; i++) {
        pthread_barrier_wait(&race_start);
        // Sixty-four queued bytes, eight writable bytes then PROT_NONE: the
        // read takes the batch, copies 8 and pushes the 56-byte suffix back.
        char *end = race_area + race_page - 8;
        ssize_t ret = read(slave_fd, end, 4096);
        race_read_ret[i] = (int)ret;
        // If the flush already returned before this read returned, the batch
        // must be gone for good — a stale pushback landing after the flush is
        // the only way bytes could survive.
        race_flush_first[i] = race_flush_done ? 1 : 0;
        pthread_barrier_wait(&race_done);
    }
    return NULL;
}

static void *flush_race_flusher(void *arg)
{
    (void)arg;
    for (int i = 0; i < FLUSH_RACE_ATTEMPTS; i++) {
        pthread_barrier_wait(&race_start);
        race_flush_ret[i] = tcflush(slave_fd, TCIFLUSH);
        race_flush_done = 1;
        pthread_barrier_wait(&race_done);
    }
    return NULL;
}

int main(void)
{
    char buf[64];
    long elapsed;
    int interrupted;

    master_fd = posix_openpt(O_RDWR | O_NOCTTY);
    if (master_fd < 0) {
        printf("test-tty-vmin-vtime: FAIL (posix_openpt: %s)\n", strerror(errno));
        return 2;
    }
    if (grantpt(master_fd) != 0 || unlockpt(master_fd) != 0) {
        printf("test-tty-vmin-vtime: FAIL (grantpt/unlockpt: %s)\n", strerror(errno));
        return 2;
    }
    char *name = ptsname(master_fd);
    if (!name) {
        printf("test-tty-vmin-vtime: FAIL (ptsname: %s)\n", strerror(errno));
        return 2;
    }
    slave_fd = open(name, O_RDWR | O_NOCTTY);
    if (slave_fd < 0) {
        printf("test-tty-vmin-vtime: FAIL (open %s: %s)\n", name, strerror(errno));
        return 2;
    }

    // 0. Harness sanity: this one passes on the unmodified kernel.
    drain();
    {
        struct write_plan plan[] = {{50, 'A'}, {100, 'B'}, {150, 'C'}};
        if (set_cc(3, 0) != 0) {
            check("vmin3_vtime0_three_bytes", 0, "tcsetattr failed");
        } else {
            pid_t w = spawn_writer(plan, 3);
            ssize_t ret = timed_read(16, buf, &elapsed, &interrupted);
            reap(w);
            report("vmin3_vtime0_three_bytes",
                   !interrupted && ret == 3 && memcmp(buf, "ABC", 3) == 0 &&
                       elapsed >= 100,
                   ret, interrupted, elapsed);
        }
    }

    drain();
    {
        char two[2] = {'X', 'Y'};
        if (set_cc(0, 0) != 0) {
            check("vmin0_vtime0_returns_available", 0, "tcsetattr failed");
        } else if (write(master_fd, two, 2) != 2) {
            check("vmin0_vtime0_returns_available", 0, "master write failed");
        } else {
            // The pty slave's input is processed by a separate reader task;
            // give it a chance to run before the non-blocking read.
            usleep(100 * 1000);
            ssize_t ret = timed_read(16, buf, &elapsed, &interrupted);
            report("vmin0_vtime0_returns_available",
                   !interrupted && ret == 2 && memcmp(buf, "XY", 2) == 0,
                   ret, interrupted, elapsed);
        }
    }

    drain();
    {
        if (set_cc(0, 0) != 0) {
            check("vmin0_vtime0_empty_returns_zero", 0, "tcsetattr failed");
        } else {
            ssize_t ret = timed_read(16, buf, &elapsed, &interrupted);
            report("vmin0_vtime0_empty_returns_zero",
                   !interrupted && ret == 0, ret, interrupted, elapsed);
        }
    }

    // 1. Linux returns as soon as the user buffer is full even when
    //    count < VMIN.  The unmodified kernel blocks here forever.
    drain();
    {
        struct write_plan plan[] = {{50, 'A'}, {100, 'B'}};
        if (set_cc(3, 0) != 0) {
            check("vmin3_vtime0_count2_returns_two", 0, "tcsetattr failed");
        } else {
            pid_t w = spawn_writer(plan, 2);
            ssize_t ret = timed_read(2, buf, &elapsed, &interrupted);
            reap(w);
            report("vmin3_vtime0_count2_returns_two",
                   !interrupted && ret == 2 && memcmp(buf, "AB", 2) == 0 &&
                       elapsed >= 80,
                   ret, interrupted, elapsed);
        }
    }

    // 2. VMIN=0 VTIME=1: empty read returns 0 after ~100ms.
    drain();
    {
        if (set_cc(0, 1) != 0) {
            check("vmin0_vtime1_empty_returns_zero", 0, "tcsetattr failed");
        } else {
            ssize_t ret = timed_read(16, buf, &elapsed, &interrupted);
            report("vmin0_vtime1_empty_returns_zero",
                   !interrupted && ret == 0 && elapsed >= 80,
                   ret, interrupted, elapsed);
        }
    }

    // 3. VMIN=0 VTIME=1: first byte wakes the read before the timer.
    drain();
    {
        struct write_plan plan[] = {{50, 'Z'}};
        if (set_cc(0, 1) != 0) {
            check("vmin0_vtime1_first_byte_wakes", 0, "tcsetattr failed");
        } else {
            pid_t w = spawn_writer(plan, 1);
            ssize_t ret = timed_read(16, buf, &elapsed, &interrupted);
            reap(w);
            report("vmin0_vtime1_first_byte_wakes",
                   !interrupted && ret == 1 && buf[0] == 'Z' && elapsed >= 30,
                   ret, interrupted, elapsed);
        }
    }

    // 4. VMIN=3 VTIME=2: one byte then silence -> return 1 after ~200ms
    //    counted from the first byte.
    drain();
    {
        struct write_plan plan[] = {{50, 'Q'}};
        if (set_cc(3, 2) != 0) {
            check("vmin3_vtime2_partial_after_timeout", 0, "tcsetattr failed");
        } else {
            pid_t w = spawn_writer(plan, 1);
            ssize_t ret = timed_read(16, buf, &elapsed, &interrupted);
            reap(w);
            report("vmin3_vtime2_partial_after_timeout",
                   !interrupted && ret == 1 && buf[0] == 'Q' && elapsed >= 180,
                   ret, interrupted, elapsed);
        }
    }

    // 5. VMIN=3 VTIME=2: the timeout fires without waiting for VMIN bytes;
    //    a second byte at 1500ms must not be required.
    drain();
    {
        struct write_plan plan[] = {{50, 'A'}, {1500, 'B'}};
        if (set_cc(3, 2) != 0) {
            check("vmin3_vtime2_does_not_wait_for_vmin", 0, "tcsetattr failed");
        } else {
            pid_t w = spawn_writer(plan, 2);
            ssize_t ret = timed_read(16, buf, &elapsed, &interrupted);
            reap(w);
            report("vmin3_vtime2_does_not_wait_for_vmin",
                   !interrupted && ret == 1 && elapsed < 1000,
                   ret, interrupted, elapsed);
        }
    }

    // 6. No first byte -> no timer runs; the read stays blocked.  Watch it
    //    from a child so the suite itself cannot hang.
    drain();
    {
        int pipefd[2];
        if (set_cc(3, 2) != 0) {
            check("vmin3_vtime2_no_first_byte_blocks", 0, "tcsetattr failed");
        } else if (pipe(pipefd) != 0) {
            check("vmin3_vtime2_no_first_byte_blocks", 0, "pipe failed");
        } else {
            pid_t pid = fork();
            if (pid == 0) {
                char b[8];
                close(pipefd[0]);
                ssize_t r = read(slave_fd, b, sizeof b);
                ssize_t w = write(pipefd[1], &r, sizeof r);
                (void)w;
                _exit(0);
            }
            close(pipefd[1]);
            usleep(800 * 1000);
            int status = 0;
            pid_t done = waitpid(pid, &status, WNOHANG);
            if (done == 0) {
                check("vmin3_vtime2_no_first_byte_blocks", 1,
                      "still blocked after 800ms");
                kill(pid, SIGKILL);
                waitpid(pid, NULL, 0);
            } else {
                ssize_t r = -99;
                ssize_t got = read(pipefd[0], &r, sizeof r);
                char detail[96];
                snprintf(detail, sizeof detail,
                         "read returned %zd (pipe got=%zd) instead of blocking",
                         r, got);
                check("vmin3_vtime2_no_first_byte_blocks", 0, detail);
            }
            close(pipefd[0]);
        }
    }

    // 7. A zero-length read returns 0 immediately.  Linux short-circuits it
    //    in vfs_read, so the VMIN>0 path must not wait for the first byte.
    drain();
    {
        if (set_cc(3, 2) != 0) {
            check("vmin3_vtime2_zero_length_returns_zero", 0, "tcsetattr failed");
        } else {
            ssize_t ret = timed_read(0, buf, &elapsed, &interrupted);
            report("vmin3_vtime2_zero_length_returns_zero",
                   !interrupted && ret == 0 && elapsed < 300,
                   ret, interrupted, elapsed);
        }
    }

    // 8. The VMIN=0 timer branch must short-circuit zero length as well.
    drain();
    {
        if (set_cc(0, 5) != 0) {
            check("vmin0_vtime5_zero_length_returns_zero", 0, "tcsetattr failed");
        } else {
            ssize_t ret = timed_read(0, buf, &elapsed, &interrupted);
            report("vmin0_vtime5_zero_length_returns_zero",
                   !interrupted && ret == 0 && elapsed < 300,
                   ret, interrupted, elapsed);
        }
    }

    // 8b. The pty master's zero-length read must return 0 immediately, like
    //     Linux's n_tty_read: with nr == 0 the wait loop never starts.  The
    //     master reads through the raw take/commit path, which used to reject
    //     an empty destination with EINVAL instead of completing with 0.
    drain();
    {
        char dummy[1];
        struct iovec iov = { .iov_base = dummy, .iov_len = 0 };
        ssize_t ret = read(master_fd, dummy, 0);
        check("master_zero_length_read_returns_zero", ret == 0,
              "read(master, buf, 0) must return 0");
        ret = readv(master_fd, &iov, 1);
        check("master_zero_length_readv_returns_zero", ret == 0,
              "readv with an empty iovec must return 0");
        int saved = fcntl(master_fd, F_GETFL);
        if (saved >= 0)
            fcntl(master_fd, F_SETFL, saved | O_NONBLOCK);
        ret = read(master_fd, dummy, 0);
        check("master_nonblocking_zero_length_returns_zero", ret == 0,
              "non-blocking read(master, buf, 0) must return 0");
        if (saved >= 0)
            fcntl(master_fd, F_SETFL, saved);
    }

    // 9. VMIN=3 VTIME=9 (900ms): VTIME is an inter-byte timer, so every new
    //    byte restarts the window.  The third byte arrives more than one
    //    VTIME after the first, but only 500ms after the second, so a correct
    //    implementation still accumulates all three.
    drain();
    {
        struct write_plan plan[] = {{50, 'A'}, {700, 'B'}, {500, 'C'}};
        if (set_cc(3, 9) != 0) {
            check("vmin3_vtime9_inter_byte_timer_restarts", 0, "tcsetattr failed");
        } else {
            pid_t w = spawn_writer(plan, 3);
            ssize_t ret = timed_read(16, buf, &elapsed, &interrupted);
            reap(w);
            report("vmin3_vtime9_inter_byte_timer_restarts",
                   !interrupted && ret == 3 && memcmp(buf, "ABC", 3) == 0 &&
                       elapsed >= 900,
                   ret, interrupted, elapsed);
        }
    }

    // 10. Linux keeps the bytes already copied to the user buffer when a later
    //     chunk hits a copy fault.  The first six buffer bytes end exactly at a
    //     page boundary; six prefetched bytes satisfy that prefix and the last
    //     two bytes live on an inaccessible page.  The delayed 'G' forces a
    //     second inner read whose copy faults, so a correct implementation
    //     returns the six-byte prefix instead of -EFAULT.
    drain();
    {
        long page = sysconf(_SC_PAGESIZE);
        char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (set_cc(8, 5) != 0) {
            check("vmin8_vtime5_partial_progress_on_fault", 0,
                  "tcsetattr failed");
        } else if (area == MAP_FAILED) {
            check("vmin8_vtime5_partial_progress_on_fault", 0,
                  "mmap failed");
        } else if (mprotect(area + page, (size_t)page, PROT_NONE) != 0) {
            check("vmin8_vtime5_partial_progress_on_fault", 0,
                  "mprotect failed");
        } else if (write(master_fd, "ABCDEF", 6) != 6) {
            check("vmin8_vtime5_partial_progress_on_fault", 0,
                  "master write failed");
        } else {
            char *end = area + page - 6;
            struct write_plan plan[] = {{200, 'G'}};
            // Let the pty reader queue the prefetched bytes before reading.
            usleep(100 * 1000);
            pid_t w = spawn_writer(plan, 1);
            ssize_t ret = timed_read(8, end, &elapsed, &interrupted);
            reap(w);
            report("vmin8_vtime5_partial_progress_on_fault",
                   !interrupted && ret == 6 && memcmp(end, "ABCDEF", 6) == 0 &&
                       elapsed >= 150,
                   ret, interrupted, elapsed);
        }
        if (area != MAP_FAILED)
            munmap(area, (size_t)page * 2);
    }

    // 11. Legacy AIO on a tty must honor VMIN/VTIME: VMIN=0 VTIME=1 returns 0
    //     after the timer, not EAGAIN immediately.
    drain();
    {
        aio_context_t ctx = 0;
        if (set_cc(0, 1) != 0) {
            check("aio_vmin0_vtime1_empty_returns_zero", 0, "tcsetattr failed");
        } else if (aio_setup(&ctx) != 0) {
            check("aio_vmin0_vtime1_empty_returns_zero", 0, "io_setup failed");
        } else {
            char aio_buf[16] = {0};
            struct iocb cb;
            struct io_event event = {0};
            struct timespec t0, t1;
            clock_gettime(CLOCK_MONOTONIC, &t0);
            long submitted = aio_submit_read(ctx, &cb, slave_fd, aio_buf,
                                             sizeof aio_buf, 0xA1);
            long got = submitted == 1 ? aio_wait_one(ctx, &event) : -1;
            clock_gettime(CLOCK_MONOTONIC, &t1);
            long wait_ms = elapsed_ms(&t0, &t1);
            char detail[160];
            snprintf(detail, sizeof detail,
                     "submit=%ld events=%ld res=%lld elapsed=%ldms", submitted,
                     got, (long long)event.res, wait_ms);
            check("aio_vmin0_vtime1_empty_returns_zero",
                  submitted == 1 && got == 1 && event.res == 0 &&
                      wait_ms >= 80,
                  detail);
            syscall(SYS_io_destroy, ctx);
        }
    }

    // 12. AIO with one byte then silence returns that byte when the inter-byte
    //     timer fires, not a zero-wait short read.
    drain();
    {
        aio_context_t ctx = 0;
        if (set_cc(3, 2) != 0) {
            check("aio_vmin3_vtime2_partial_after_timeout", 0,
                  "tcsetattr failed");
        } else if (aio_setup(&ctx) != 0) {
            check("aio_vmin3_vtime2_partial_after_timeout", 0,
                  "io_setup failed");
        } else {
            char aio_buf[16] = {0};
            struct iocb cb;
            struct io_event event = {0};
            struct timespec t0, t1;
            struct write_plan plan[] = {{50, 'Q'}};
            pid_t w = spawn_writer(plan, 1);
            clock_gettime(CLOCK_MONOTONIC, &t0);
            long submitted = aio_submit_read(ctx, &cb, slave_fd, aio_buf,
                                             sizeof aio_buf, 0xA2);
            long got = submitted == 1 ? aio_wait_one(ctx, &event) : -1;
            clock_gettime(CLOCK_MONOTONIC, &t1);
            reap(w);
            long wait_ms = elapsed_ms(&t0, &t1);
            char detail[160];
            snprintf(detail, sizeof detail,
                     "submit=%ld events=%ld res=%lld elapsed=%ldms", submitted,
                     got, (long long)event.res, wait_ms);
            check("aio_vmin3_vtime2_partial_after_timeout",
                  submitted == 1 && got == 1 && event.res == 1 &&
                      aio_buf[0] == 'Q' && wait_ms >= 180,
                  detail);
            syscall(SYS_io_destroy, ctx);
        }
    }

    // 13. Without VTIME the AIO read still waits for min(VMIN, count), so it
    //     must not complete with EAGAIN while bytes are still arriving.
    drain();
    {
        aio_context_t ctx = 0;
        if (set_cc(3, 0) != 0) {
            check("aio_vmin3_vtime0_waits_for_vmin", 0, "tcsetattr failed");
        } else if (aio_setup(&ctx) != 0) {
            check("aio_vmin3_vtime0_waits_for_vmin", 0, "io_setup failed");
        } else {
            char aio_buf[16] = {0};
            struct iocb cb;
            struct io_event event = {0};
            struct timespec t0, t1;
            struct write_plan plan[] = {{50, 'A'}, {150, 'B'}, {150, 'C'}};
            pid_t w = spawn_writer(plan, 3);
            clock_gettime(CLOCK_MONOTONIC, &t0);
            long submitted = aio_submit_read(ctx, &cb, slave_fd, aio_buf,
                                             sizeof aio_buf, 0xA3);
            long got = submitted == 1 ? aio_wait_one(ctx, &event) : -1;
            clock_gettime(CLOCK_MONOTONIC, &t1);
            reap(w);
            long wait_ms = elapsed_ms(&t0, &t1);
            char detail[160];
            snprintf(detail, sizeof detail,
                     "submit=%ld events=%ld res=%lld elapsed=%ldms", submitted,
                     got, (long long)event.res, wait_ms);
            check("aio_vmin3_vtime0_waits_for_vmin",
                  submitted == 1 && got == 1 && event.res == 3 &&
                      memcmp(aio_buf, "ABC", 3) == 0 && wait_ms >= 250,
                  detail);
            syscall(SYS_io_destroy, ctx);
        }
    }

    // 14. A blocking read keeps the termios snapshot it started with while a
    //     concurrent tcsetattr completes immediately (Linux releases
    //     termios_rwsem while the read sleeps). The VMIN=0/VTIME=8 read still
    //     returns after its original ~800ms deadline, not when the new
    //     VMIN=0/VTIME=0 takes effect.
    drain();
    {
        int pipefd[2];
        struct set_report {
            int rc;
            long ms;
        };
        if (set_cc(0, 8) != 0) {
            check("vmin0_vtime8_tcset_during_read_keeps_deadline", 0,
                  "tcsetattr failed");
        } else if (pipe(pipefd) != 0) {
            check("vmin0_vtime8_tcset_during_read_keeps_deadline", 0,
                  "pipe failed");
        } else {
            pid_t pid = fork();
            if (pid == 0) {
                close(pipefd[0]);
                usleep(200 * 1000);
                struct timespec c0, c1;
                clock_gettime(CLOCK_MONOTONIC, &c0);
                int rc = set_cc(0, 0);
                clock_gettime(CLOCK_MONOTONIC, &c1);
                struct set_report report = {rc, elapsed_ms(&c0, &c1)};
                ssize_t w = write(pipefd[1], &report, sizeof report);
                (void)w;
                _exit(0);
            }
            close(pipefd[1]);
            char b[16];
            struct timespec t0, t1;
            clock_gettime(CLOCK_MONOTONIC, &t0);
            ssize_t ret = read(slave_fd, b, sizeof b);
            clock_gettime(CLOCK_MONOTONIC, &t1);
            long read_ms = elapsed_ms(&t0, &t1);
            struct set_report report = {-1, -1};
            ssize_t got = read(pipefd[0], &report, sizeof report);
            waitpid(pid, NULL, 0);
            close(pipefd[0]);
            struct termios after;
            int vt = tcgetattr(slave_fd, &after) == 0 ? after.c_cc[VTIME] : -1;
            char detail[192];
            snprintf(detail, sizeof detail,
                     "ret=%zd read_ms=%ld child_rc=%d child_ms=%ld vt=%d got=%zd",
                     ret, read_ms, report.rc, report.ms, vt, got);
            check("vmin0_vtime8_tcset_during_read_keeps_deadline",
                  ret == 0 && read_ms >= 650 &&
                      got == (ssize_t)sizeof report && report.rc == 0 &&
                      report.ms < 300 && vt == 0,
                  detail);
        }
    }

    // 15. The same rule for a VMIN>0/VTIME=0 read: the setter must not block
    //     behind the reader, and the reader must stay blocked because its
    //     snapshot still requires three bytes.
    drain();
    {
        int set_pipe[2];
        int read_pipe[2];
        struct set_report {
            int rc;
            long ms;
        };
        if (set_cc(3, 0) != 0) {
            check("vmin3_vtime0_tcset_while_blocked", 0, "tcsetattr failed");
        } else if (pipe(set_pipe) != 0 || pipe(read_pipe) != 0) {
            check("vmin3_vtime0_tcset_while_blocked", 0, "pipe failed");
        } else {
            pid_t setter = fork();
            if (setter == 0) {
                close(set_pipe[0]);
                close(read_pipe[0]);
                close(read_pipe[1]);
                usleep(200 * 1000);
                struct timespec c0, c1;
                clock_gettime(CLOCK_MONOTONIC, &c0);
                int rc = set_cc(0, 0);
                clock_gettime(CLOCK_MONOTONIC, &c1);
                struct set_report report = {rc, elapsed_ms(&c0, &c1)};
                ssize_t w = write(set_pipe[1], &report, sizeof report);
                (void)w;
                _exit(0);
            }
            pid_t reader = fork();
            if (reader == 0) {
                char b[16];
                close(set_pipe[0]);
                close(set_pipe[1]);
                close(read_pipe[0]);
                ssize_t r = read(slave_fd, b, sizeof b);
                ssize_t w = write(read_pipe[1], &r, sizeof r);
                (void)w;
                _exit(0);
            }
            close(set_pipe[1]);
            close(read_pipe[1]);
            struct set_report report = {-1, -1};
            ssize_t got = read(set_pipe[0], &report, sizeof report);
            waitpid(setter, NULL, 0);
            close(set_pipe[0]);
            // Give a wrongly-woken reader time to return before probing it.
            usleep(200 * 1000);
            int status = 0;
            pid_t done = waitpid(reader, &status, WNOHANG);
            long read_result = -99;
            if (done == 0) {
                read_result = -1; // still blocked, as expected
                kill(reader, SIGKILL);
                waitpid(reader, NULL, 0);
            } else {
                ssize_t r = -99;
                ssize_t rg = read(read_pipe[0], &r, sizeof r);
                if (rg == (ssize_t)sizeof r)
                    read_result = (long)r;
            }
            close(read_pipe[0]);
            char detail[192];
            snprintf(detail, sizeof detail,
                     "setter_rc=%d setter_ms=%ld got=%zd reader=%ld",
                     report.rc, report.ms, got, read_result);
            check("vmin3_vtime0_tcset_while_blocked",
                  got == (ssize_t)sizeof report && report.rc == 0 &&
                      report.ms < 300 && read_result == -1,
                  detail);
        }
    }

    // 16. A user-copy fault inside one tty chunk returns the copied prefix as
    //     a short read (Linux's do_tty_read accumulates the copy_to_iter
    //     prefix).  All eight bytes arrive in a single chunk and the copy
    //     faults at byte seven because the buffer crosses into a PROT_NONE
    //     page, so a correct implementation returns 6 with "ABCDEF" instead
    //     of -EFAULT.
    drain();
    {
        long page = sysconf(_SC_PAGESIZE);
        char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (set_cc(8, 5) != 0) {
            check("vmin8_vtime5_partial_copy_returns_prefix", 0,
                  "tcsetattr failed");
        } else if (area == MAP_FAILED) {
            check("vmin8_vtime5_partial_copy_returns_prefix", 0,
                  "mmap failed");
        } else if (mprotect(area + page, (size_t)page, PROT_NONE) != 0) {
            check("vmin8_vtime5_partial_copy_returns_prefix", 0,
                  "mprotect failed");
        } else if (write(master_fd, "ABCDEFGH", 8) != 8) {
            check("vmin8_vtime5_partial_copy_returns_prefix", 0,
                  "master write failed");
        } else {
            char *end = area + page - 6;
            // Let the pty reader queue the prefetched bytes before reading.
            usleep(100 * 1000);
            ssize_t ret = timed_read(8, end, &elapsed, &interrupted);
            report("vmin8_vtime5_partial_copy_returns_prefix",
                   !interrupted && ret == 6 && memcmp(end, "ABCDEF", 6) == 0,
                   ret, interrupted, elapsed);
        }
        if (area != MAP_FAILED)
            munmap(area, (size_t)page * 2);
    }

    // 17. The same short-read rule for readv with a single iovec spanning the
    //     page boundary, covering the iovec write path.
    drain();
    {
        long page = sysconf(_SC_PAGESIZE);
        char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (set_cc(8, 5) != 0) {
            check("readv_partial_copy_returns_prefix", 0, "tcsetattr failed");
        } else if (area == MAP_FAILED) {
            check("readv_partial_copy_returns_prefix", 0, "mmap failed");
        } else if (mprotect(area + page, (size_t)page, PROT_NONE) != 0) {
            check("readv_partial_copy_returns_prefix", 0, "mprotect failed");
        } else if (write(master_fd, "ABCDEFGH", 8) != 8) {
            check("readv_partial_copy_returns_prefix", 0,
                  "master write failed");
        } else {
            char *end = area + page - 6;
            struct iovec iov = {.iov_base = end, .iov_len = 8};
            // Let the pty reader queue the prefetched bytes before reading.
            usleep(100 * 1000);
            ssize_t ret = timed_readv(&iov, 1, &elapsed, &interrupted);
            report("readv_partial_copy_returns_prefix",
                   !interrupted && ret == 6 && memcmp(end, "ABCDEF", 6) == 0,
                   ret, interrupted, elapsed);
        }
        if (area != MAP_FAILED)
            munmap(area, (size_t)page * 2);
    }

    // 18. Linux rejects positioned reads on a tty: tty_open calls
    //     nonseekable_open, which clears FMODE_PREAD, and ksys_pread64 then
    //     reports ESPIPE without touching the terminal queue
    //     (fs/open.c:1560-1563, fs/read_write.c:753-766).  The pending byte
    //     must survive the failed call for a later plain read.
    drain();
    {
        if (set_cc(3, 2) != 0) {
            check("pread64_tty_returns_espipe", 0, "tcsetattr failed");
        } else if (write(master_fd, "x", 1) != 1) {
            check("pread64_tty_returns_espipe", 0, "master write failed");
        } else {
            char pbuf[8] = {0};
            int err = 0;
            // Let the pty reader queue the byte before the positioned read.
            usleep(100 * 1000);
            ssize_t ret = timed_pread(pbuf, sizeof pbuf, 42, &elapsed,
                                      &interrupted, &err);
            // The rejected call must leave the queued byte to read(2).
            char follow = 0;
            long follow_ms = 0;
            int follow_int = 0;
            ssize_t got = timed_read(1, &follow, &follow_ms, &follow_int);
            char detail[192];
            snprintf(detail, sizeof detail,
                     "ret=%zd err=%d got=%zd follow=%d elapsed=%ldms", ret,
                     err, got, got > 0 ? (unsigned char)follow : -1, elapsed);
            check("pread64_tty_returns_espipe",
                  !interrupted && ret == -1 && err == ESPIPE && got == 1 &&
                      follow == 'x',
                  detail);
        }
    }

    // 18b. The FMODE_PREAD capability is tested before any user-buffer import
    //      (fs/read_write.c), so an unreadable iovec must still report ESPIPE
    //      on a tty -- not EFAULT.  This is the ordering pair for the stream
    //      devices: /dev/random with the same bad pointer reports EFAULT,
    //      because its capability is open and the fault belongs to the copy.
    drain();
    {
        if (set_cc(3, 2) != 0) {
            check("pread64_tty_bad_ptr_still_espipe", 0, "tcsetattr failed");
        } else if (write(master_fd, "y", 1) != 1) {
            check("pread64_tty_bad_ptr_still_espipe", 0, "master write failed");
        } else {
            int err = 0;
            usleep(100 * 1000);
            ssize_t ret = timed_pread((void *)0x10, 8, 42, &elapsed,
                                      &interrupted, &err);
            // The queued byte must survive: the capability gate rejects the
            // call before the iovec is ever looked at.
            char follow = 0;
            long follow_ms = 0;
            int follow_int = 0;
            ssize_t got = timed_read(1, &follow, &follow_ms, &follow_int);
            char detail[192];
            snprintf(detail, sizeof detail,
                     "ret=%zd err=%d got=%zd follow=%d elapsed=%ldms", ret,
                     err, got, got > 0 ? (unsigned char)follow : -1, elapsed);
            check("pread64_tty_bad_ptr_still_espipe",
                  !interrupted && ret == -1 && err == ESPIPE && got == 1 &&
                      follow == 'y',
                  detail);
        }
    }

    // 19. preadv with a non-negative offset is the same positioned read and
    //     must report ESPIPE on a tty.  preadv2 with offset -1 is not
    //     positioned and keeps the plain readv semantics (it reads at the
    //     current file position like readv).
    drain();
    {
        if (set_cc(3, 0) != 0) {
            check("preadv_tty_returns_espipe", 0, "tcsetattr failed");
        } else if (write(master_fd, "abc", 3) != 3) {
            check("preadv_tty_returns_espipe", 0, "master write failed");
        } else {
            char b[8] = {0};
            struct iovec iov = {.iov_base = b, .iov_len = sizeof b};
            int err = 0;
            usleep(100 * 1000);
            ssize_t ret = timed_preadv(&iov, 1, 7, &elapsed, &interrupted,
                                       &err);
            char detail[192];
            snprintf(detail, sizeof detail, "ret=%zd err=%d elapsed=%ldms",
                     ret, err, elapsed);
            check("preadv_tty_returns_espipe",
                  !interrupted && ret == -1 && err == ESPIPE, detail);

            // offset -1 is not a positioned read: it must consume like
            // readv, so the bytes the rejected call left behind appear here.
            memset(b, 0, sizeof b);
            iov.iov_base = b;
            iov.iov_len = sizeof b;
            long follow_ms = 0;
            int follow_int = 0;
            ssize_t got = timed_preadv(&iov, 1, -1, &follow_ms, &follow_int,
                                       &err);
            snprintf(detail, sizeof detail, "ret=%zd err=%d buf=%.3s", got,
                     err, b);
            check("preadv2_minus1_tty_reads_normally",
                  !follow_int && got == 3 && memcmp(b, "abc", 3) == 0, detail);
        }
    }

    // 20. Linux do_preadv tests FMODE_PREAD before importing the iovec
    //     (fs/read_write.c:1121-1139), so a positional read on a tty reports
    //     ESPIPE even when the iovec array itself is unreadable.  The
    //     capability check must not depend on the user vector address.
    drain();
    {
        struct iovec *bad = (struct iovec *)(uintptr_t)0x8;
        int err = 0;
        errno = 0;
        ssize_t ret = preadv(slave_fd, bad, 1, 7);
        err = errno;
        char detail[192];
        snprintf(detail, sizeof detail, "ret=%zd err=%d", ret, err);
        check("preadv_bad_iovec_tty_returns_espipe",
              ret == -1 && err == ESPIPE, detail);
    }

    // 21. Linux io_uring dispatches reads through the file's read_iter with
    //     no FMODE_PREAD gate (fs/io_uring/rw.c), so a positioned SQE on a
    //     tty must still deliver line-discipline input instead of ESPIPE —
    //     the synchronous pread rejection must not leak into this path.
    drain();
    {
        struct uring ring;
        if (set_cc(0, 0) != 0) {
            check("io_uring_tty_offset_read_delivers_input", 0,
                  "tcsetattr failed");
        } else if (uring_open(&ring) != 0) {
            check("io_uring_tty_offset_read_delivers_input", 0,
                  "io_uring setup failed");
        } else {
            char ubuf[8] = {0};
            char vbuf[8] = {0};
            struct iovec iov = {.iov_base = vbuf, .iov_len = sizeof vbuf};
            int ok = 1;
            long res = -999;
            if (write(master_fd, "z", 1) != 1) {
                ok = 0;
            } else {
                usleep(100 * 1000);
                res = uring_submit_read(&ring, URING_OP_READ, slave_fd, 5,
                                        ubuf, sizeof ubuf, NULL);
                ok = res == 1 && ubuf[0] == 'z';
            }
            if (ok && write(master_fd, "y", 1) == 1) {
                usleep(100 * 1000);
                res = uring_submit_read(&ring, URING_OP_READV, slave_fd, 7,
                                        NULL, 0, &iov);
                ok = res == 1 && vbuf[0] == 'y';
            } else {
                ok = 0;
            }
            char detail[192];
            snprintf(detail, sizeof detail, "res=%ld ub0=%d v0=%d", res,
                     (unsigned char)ubuf[0], (unsigned char)vbuf[0]);
            check("io_uring_tty_offset_read_delivers_input", ok, detail);
            close(ring.fd);
        }
    }

    // 16. A raw read switched to canonical mid-wait must return the complete
    //     line even when it is shorter than the entry VMIN.  Linux's
    //     n_tty_read breaks out after copying a canonical line; the entry
    //     minimum only governs the non-canonical copy.  Without this, a
    //     VMIN=5 read switched to canonical on "hi\n" would sleep forever.
    drain();
    {
        int ready_pipe[2];
        int read_pipe[2];
        struct read_report {
            ssize_t ret;
            char data[16];
        };
        if (set_cc(5, 0) != 0) {
            check("vmin5_vtime0_canonical_switch_returns_line", 0,
                  "tcsetattr failed");
        } else if (pipe(ready_pipe) != 0 || pipe(read_pipe) != 0) {
            check("vmin5_vtime0_canonical_switch_returns_line", 0,
                  "pipe failed");
        } else {
            pid_t reader = fork();
            if (reader == 0) {
                char b[16];
                struct read_report report = {-99, {0}};
                close(ready_pipe[0]);
                close(read_pipe[0]);
                char ready = 'R';
                ssize_t w = write(ready_pipe[1], &ready, 1);
                (void)w;
                report.ret = read(slave_fd, b, sizeof b);
                if (report.ret > 0) {
                    size_t n = (size_t)report.ret < sizeof report.data
                                   ? (size_t)report.ret
                                   : sizeof report.data;
                    memcpy(report.data, b, n);
                }
                w = write(read_pipe[1], &report, sizeof report);
                (void)w;
                _exit(0);
            }
            close(ready_pipe[1]);
            close(read_pipe[1]);
            char ready = 0;
            ssize_t got_ready = read(ready_pipe[0], &ready, 1);
            close(ready_pipe[0]);
            // Let the child enter the raw blocking read before switching.
            usleep(200 * 1000);
            int rc = got_ready == 1 ? set_canonical() : -1;
            ssize_t wrote = rc == 0 ? write(master_fd, "hi\n", 3) : -1;
            // A correct read returns on the line; a broken one sleeps on.
            usleep(500 * 1000);
            int status = 0;
            pid_t done = waitpid(reader, &status, WNOHANG);
            struct read_report report = {-99, {0}};
            long read_result = -99;
            if (done == 0) {
                kill(reader, SIGKILL);
                waitpid(reader, NULL, 0);
            } else {
                ssize_t rg = read(read_pipe[0], &report, sizeof report);
                if (rg == (ssize_t)sizeof report)
                    read_result = (long)report.ret;
            }
            close(read_pipe[0]);
            char detail[192];
            snprintf(detail, sizeof detail,
                     "rc=%d wrote=%zd reader=%ld", rc, wrote, read_result);
            check("vmin5_vtime0_canonical_switch_returns_line",
                  rc == 0 && wrote == 3 && read_result == 3 &&
                      memcmp(report.data, "hi\n", 3) == 0,
                  detail);
        }
    }

    // 20. A canonical read switched to raw mid-wait must finish on the byte
    //     that arrives after the switch: the read sampled its policy at entry
    //     (ICANON, VMIN=1), so one byte completes it even though the new raw
    //     mode asks for VMIN=3/VTIME=0.  Without the unified helper path the
    //     reader keeps polling under the new occupied>=VMIN predicate and
    //     sleeps until the watchdog kills it.
    drain();
    {
        int ready_pipe[2];
        int read_pipe[2];
        struct read_report {
            ssize_t ret;
            char data[16];
        };
        if (set_canonical() != 0) {
            check("vmin1_canonical_blocked_switch_raw_returns_byte", 0,
                  "tcsetattr failed");
        } else if (pipe(ready_pipe) != 0 || pipe(read_pipe) != 0) {
            check("vmin1_canonical_blocked_switch_raw_returns_byte", 0,
                  "pipe failed");
        } else {
            pid_t reader = fork();
            if (reader == 0) {
                char b[8];
                struct read_report report = {-99, {0}};
                close(ready_pipe[0]);
                close(read_pipe[0]);
                char ready = 'R';
                ssize_t w = write(ready_pipe[1], &ready, 1);
                (void)w;
                report.ret = read(slave_fd, b, sizeof b);
                if (report.ret > 0) {
                    size_t n = (size_t)report.ret < sizeof report.data
                                   ? (size_t)report.ret
                                   : sizeof report.data;
                    memcpy(report.data, b, n);
                }
                w = write(read_pipe[1], &report, sizeof report);
                (void)w;
                _exit(0);
            }
            close(ready_pipe[1]);
            close(read_pipe[1]);
            char ready = 0;
            ssize_t got_ready = read(ready_pipe[0], &ready, 1);
            close(ready_pipe[0]);
            // Let the child enter the canonical blocking read before switching.
            usleep(200 * 1000);
            int rc = got_ready == 1 ? set_cc(3, 0) : -1;
            usleep(50 * 1000);
            ssize_t wrote = rc == 0 ? write(master_fd, "x", 1) : -1;
            // A correct read returns the pending byte; a broken one sleeps on.
            usleep(800 * 1000);
            int status = 0;
            pid_t done = waitpid(reader, &status, WNOHANG);
            struct read_report report = {-99, {0}};
            long read_result = -99;
            if (done == 0) {
                kill(reader, SIGKILL);
                waitpid(reader, NULL, 0);
            } else {
                ssize_t rg = read(read_pipe[0], &report, sizeof report);
                if (rg == (ssize_t)sizeof report)
                    read_result = (long)report.ret;
            }
            close(read_pipe[0]);
            char detail[192];
            snprintf(detail, sizeof detail,
                     "rc=%d wrote=%zd reader=%ld", rc, wrote, read_result);
            check("vmin1_canonical_blocked_switch_raw_returns_byte",
                  rc == 0 && wrote == 1 && read_result == 1 &&
                      memcmp(report.data, "x", 1) == 0,
                  detail);
        }
    }

    // 18. A short copy must not consume tty input that never reached the
    //     user buffer.  3000 bytes (below the 4096-byte line-discipline
    //     buffer) are queued and the request crosses into a PROT_NONE page
    //     after six writable bytes: the read returns 6, and a follow-up
    //     read must recover the remaining 2994 bytes.  Linux's do_tty_read
    //     advances the read buffer only past the bytes actually copied, so
    //     popping the whole chunk before copying silently drops the
    //     un-copied suffix.
    drain();
    {
        enum { TOTAL = 3000, PREFIX = 6 };
        long page = sysconf(_SC_PAGESIZE);
        char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        char *sent = malloc(TOTAL);
        char *back = malloc(TOTAL);
        if (set_cc(8, 5) != 0) {
            check("tty_short_copy_keeps_unconsumed_input", 0,
                  "tcsetattr failed");
        } else if (area == MAP_FAILED || sent == NULL || back == NULL) {
            check("tty_short_copy_keeps_unconsumed_input", 0,
                  "allocation failed");
        } else if (mprotect(area + page, (size_t)page, PROT_NONE) != 0) {
            check("tty_short_copy_keeps_unconsumed_input", 0,
                  "mprotect failed");
        } else {
            for (int i = 0; i < TOTAL; i++)
                sent[i] = (char)('A' + i % 26);
            ssize_t wrote = 0;
            while (wrote < TOTAL) {
                ssize_t w = write(master_fd, sent + wrote, TOTAL - wrote);
                if (w <= 0)
                    break;
                wrote += w;
            }
            // Let the pty reader queue the bytes before reading.
            usleep(100 * 1000);
            char *end = area + page - PREFIX;
            ssize_t ret = timed_read(TOTAL, end, &elapsed, &interrupted);
            ssize_t drained = 0;
            for (int i = 0; i < 16 && drained < TOTAL - PREFIX; i++) {
                ssize_t r = timed_read(TOTAL - PREFIX - drained,
                                       back + drained, &elapsed, &interrupted);
                if (r <= 0)
                    break;
                drained += r;
            }
            char detail[160];
            snprintf(detail, sizeof detail,
                     "wrote=%zd ret=%zd drained=%zd", wrote, ret, drained);
            check("tty_short_copy_keeps_unconsumed_input",
                  wrote == TOTAL && ret == PREFIX && drained == TOTAL - PREFIX &&
                      memcmp(end, sent, PREFIX) == 0 &&
                      memcmp(back, sent + PREFIX, TOTAL - PREFIX) == 0,
                  detail);
        }
        if (area != MAP_FAILED)
            munmap(area, (size_t)page * 2);
        free(sent);
        free(back);
    }

    // 19. poll() readiness uses the Linux threshold (n_tty.c:1910:
    //     `amt = poll && !TIME_CHAR && MIN_CHAR ? MIN_CHAR : 1`): with
    //     VMIN=5 VTIME=1 a single queued byte already reports POLLIN.
    drain();
    {
        if (set_cc(5, 1) != 0) {
            check("vmin5_vtime1_poll_ready_after_one_byte", 0,
                  "tcsetattr failed");
        } else if (write(master_fd, "Q", 1) != 1) {
            check("vmin5_vtime1_poll_ready_after_one_byte", 0,
                  "master write failed");
        } else {
            usleep(100 * 1000);
            struct pollfd pfd;
            pfd.fd = slave_fd;
            pfd.events = POLLIN;
            pfd.revents = 0;
            int pr = poll(&pfd, 1, 500);
            char detail[96];
            snprintf(detail, sizeof detail, "poll=%d revents=%#x", pr,
                     pfd.revents);
            check("vmin5_vtime1_poll_ready_after_one_byte",
                  pr == 1 && (pfd.revents & POLLIN) != 0, detail);
        }
    }

    // 20. Without VTIME the VMIN threshold still applies to poll: one byte
    //     below VMIN=5 must not report POLLIN (test-tty-canon-switch
    //     subtest4 semantics).
    drain();
    {
        if (set_cc(5, 0) != 0) {
            check("vmin5_vtime0_poll_waits_for_vmin", 0, "tcsetattr failed");
        } else if (write(master_fd, "Q", 1) != 1) {
            check("vmin5_vtime0_poll_waits_for_vmin", 0, "master write failed");
        } else {
            usleep(100 * 1000);
            struct pollfd pfd;
            pfd.fd = slave_fd;
            pfd.events = POLLIN;
            pfd.revents = 0;
            int pr = poll(&pfd, 1, 300);
            char detail[96];
            snprintf(detail, sizeof detail, "poll=%d revents=%#x", pr,
                     pfd.revents);
            check("vmin5_vtime0_poll_waits_for_vmin", pr == 0, detail);
        }
    }

    // 20b. The same VMIN threshold is honored through the select() mux
    //      entry point: one byte below VMIN=5 must not report readability,
    //      and satisfaction of VMIN must.
    drain();
    {
        if (set_cc(5, 0) != 0) {
            check("vmin5_vtime0_select_waits_for_vmin", 0, "tcsetattr failed");
        } else if (write(master_fd, "Q", 1) != 1) {
            check("vmin5_vtime0_select_waits_for_vmin", 0,
                  "master write failed");
        } else {
            usleep(100 * 1000);
            fd_set rfds;
            FD_ZERO(&rfds);
            FD_SET(slave_fd, &rfds);
            struct timeval tv = {0, 300 * 1000};
            int sr = select(slave_fd + 1, &rfds, NULL, NULL, &tv);
            char detail[96];
            snprintf(detail, sizeof detail, "select=%d", sr);
            check("vmin5_vtime0_select_waits_for_vmin", sr == 0, detail);
            if (write(master_fd, "WXYZ", 4) == 4) {
                usleep(100 * 1000);
                FD_ZERO(&rfds);
                FD_SET(slave_fd, &rfds);
                tv.tv_sec = 0;
                tv.tv_usec = 300 * 1000;
                sr = select(slave_fd + 1, &rfds, NULL, NULL, &tv);
                snprintf(detail, sizeof detail, "select-full=%d", sr);
                check("vmin5_vtime0_select_ready_at_vmin", sr == 1, detail);
            } else {
                check("vmin5_vtime0_select_ready_at_vmin", 0,
                      "master write failed");
            }
        }
    }

    // 20c. The epoll() mux entry point sees the same threshold.
    drain();
    {
        if (set_cc(5, 0) != 0) {
            check("vmin5_vtime0_epoll_waits_for_vmin", 0, "tcsetattr failed");
        } else if (write(master_fd, "Q", 1) != 1) {
            check("vmin5_vtime0_epoll_waits_for_vmin", 0,
                  "master write failed");
        } else {
            usleep(100 * 1000);
            int ep = epoll_create1(0);
            struct epoll_event ev;
            memset(&ev, 0, sizeof ev);
            ev.events = EPOLLIN;
            ev.data.fd = slave_fd;
            int added =
                ep >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, slave_fd, &ev) == 0;
            int er = -1;
            if (added) {
                struct epoll_event out;
                er = epoll_wait(ep, &out, 1, 300);
            }
            char detail[96];
            snprintf(detail, sizeof detail, "epoll=%d added=%d", er, added);
            check("vmin5_vtime0_epoll_waits_for_vmin", added && er == 0, detail);
            if (added && write(master_fd, "WXYZ", 4) == 4) {
                usleep(100 * 1000);
                struct epoll_event out;
                er = epoll_wait(ep, &out, 1, 300);
                snprintf(detail, sizeof detail, "epoll-full=%d", er);
                check("vmin5_vtime0_epoll_ready_at_vmin", er == 1, detail);
            } else {
                check("vmin5_vtime0_epoll_ready_at_vmin", 0,
                      "epoll setup or master write failed");
            }
            if (ep >= 0) {
                close(ep);
            }
        }
    }

    // 21. Concurrent short-copy pushback vs TCIFLUSH (thread pair above):
    //     whenever the flush returns before the read returns, none of that
    //     batch may be readable afterwards.
    {
        enum { SENT = 64 };
        int revived = 0, raced = 0;
        char detail[192] = "none";
        pthread_t reader_th, flusher_th;
        race_page = sysconf(_SC_PAGESIZE);
        race_area = mmap(NULL, (size_t)race_page * 2, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        int setup_ok =
            race_area != MAP_FAILED &&
            mprotect(race_area + race_page, (size_t)race_page, PROT_NONE) == 0 &&
            pthread_barrier_init(&race_start, NULL, 3) == 0 &&
            pthread_barrier_init(&race_done, NULL, 3) == 0 && set_cc(0, 0) == 0;
        if (!setup_ok) {
            check("flush_race_drops_stale_pushback", 0, "setup failed");
        } else if (pthread_create(&reader_th, NULL, flush_race_reader, NULL) !=
                       0 ||
                   pthread_create(&flusher_th, NULL, flush_race_flusher,
                                  NULL) != 0) {
            check("flush_race_drops_stale_pushback", 0, "pthread_create failed");
        } else {
            for (int i = 0; i < FLUSH_RACE_ATTEMPTS; i++) {
                char sent[SENT];
                memset(sent, 'A' + (i % 26), sizeof sent);
                drain();
                ssize_t wrote = 0;
                while (wrote < (ssize_t)sizeof sent) {
                    ssize_t w =
                        write(master_fd, sent + wrote, sizeof sent - wrote);
                    if (w <= 0)
                        break;
                    wrote += w;
                }
                // Let the pty reader queue the batch before the race.
                usleep(20 * 1000);
                race_flush_done = 0;
                pthread_barrier_wait(&race_start);
                pthread_barrier_wait(&race_done);
                if (race_flush_first[i] && race_flush_ret[i] == 0) {
                    raced++;
                    char tmp[256];
                    ssize_t rest = read(slave_fd, tmp, sizeof tmp);
                    if (rest > 0) {
                        revived++;
                        if (revived == 1)
                            snprintf(detail, sizeof detail,
                                     "attempt %d revived %zd bytes (read=%d)",
                                     i, rest, race_read_ret[i]);
                    }
                }
            }
            pthread_join(reader_th, NULL);
            pthread_join(flusher_th, NULL);
            char summary[256];
            if (revived == 0)
                snprintf(summary, sizeof summary,
                         "attempts=%d flush-first=%d revived=0",
                         FLUSH_RACE_ATTEMPTS, raced);
            else
                snprintf(summary, sizeof summary,
                         "attempts=%d flush-first=%d revived=%d first: %s",
                         FLUSH_RACE_ATTEMPTS, raced, revived, detail);
            check("flush_race_drops_stale_pushback", revived == 0, summary);
        }
    }

    // 22. An AIO tty read whose user buffer becomes inaccessible between
    //     submit and copy must report EFAULT WITHOUT consuming the input.
    //     Linux AIO copies straight through read_iter's copy_to_iter, which
    //     advances only the copied prefix; the old kernel-Vec staging read
    //     the input first and dropped it when the user copy failed.
    drain();
    {
        long page = sysconf(_SC_PAGESIZE);
        char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        aio_context_t ctx = 0;
        if (set_cc(1, 0) != 0) {
            check("aio_faulty_buffer_keeps_input", 0, "tcsetattr failed");
        } else if (area == MAP_FAILED || aio_setup(&ctx) != 0) {
            check("aio_faulty_buffer_keeps_input", 0, "setup failed");
        } else {
            struct iocb cb;
            struct io_event event = {0};
            // Submit while the buffer is still valid and no input is queued:
            // the VMIN=1 read blocks in the worker, so the mapping change
            // below deterministically lands before the copy.
            long submitted =
                aio_submit_read(ctx, &cb, slave_fd, area + page, 16, 0xA2);
            usleep(50 * 1000);
            int prot = mprotect(area + page, (size_t)page, PROT_NONE);
            ssize_t wrote = write(master_fd, "HELLO", 5);
            long got = submitted == 1 ? aio_wait_one(ctx, &event) : -1;
            char back[16] = {0};
            ssize_t ret = timed_read(16, back, &elapsed, &interrupted);
            char detail[192];
            snprintf(detail, sizeof detail,
                     "submit=%ld prot=%d wrote=%zd events=%ld res=%lld "
                     "back=%zd",
                     submitted, prot, wrote, got, (long long)event.res, ret);
            check("aio_faulty_buffer_keeps_input",
                  submitted == 1 && prot == 0 && wrote == 5 && got == 1 &&
                      event.res == -EFAULT && ret == 5 &&
                      memcmp(back, "HELLO", 5) == 0,
                  detail);
        }
        if (area != MAP_FAILED)
            munmap(area, (size_t)page * 2);
        syscall(SYS_io_destroy, ctx);
    }

    // 23. Concurrent short-copy readers must neither panic (the old shared
    //     pushback stash asserted once two in-flight chunks were both
    //     returned) nor lose or duplicate input: every queued byte reaches
    //     exactly one reader or is still readable afterwards.
    {
        enum { ATTEMPTS = 30, BATCH = 4096 };
        int lost = 0;
        char detail[192] = "none";
        if (set_cc(0, 0) != 0) {
            check("concurrent_short_copy_accounting", 0, "tcsetattr failed");
        }
        for (int i = 0; i < ATTEMPTS && !lost; i++) {
            char *sent = malloc(BATCH);
            char *back = malloc(BATCH * 2);
            if (!sent || !back) {
                free(sent);
                free(back);
                check("concurrent_short_copy_accounting", 0, "malloc failed");
                break;
            }
            memset(sent, 'A' + (i % 26), BATCH);
            drain();
            ssize_t wrote = 0;
            while (wrote < BATCH) {
                ssize_t w = write(master_fd, sent + wrote, BATCH - wrote);
                if (w <= 0)
                    break;
                wrote += w;
            }
            // Two children short-copy concurrently: each request sees up to
            // the whole batch but its buffer faults after eight bytes.
            long page = sysconf(_SC_PAGESIZE);
            char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            int accounted = 0;
            if (area != MAP_FAILED &&
                mprotect(area + page, (size_t)page, PROT_NONE) == 0) {
                char *end = area + page - 8;
                int pipes[2];
                if (pipe(pipes) == 0) {
                    pid_t kids[2] = {0, 0};
                    for (int which = 0; which < 2; which++) {
                        pid_t child = fork();
                        if (child == 0) {
                            close(pipes[0]);
                            ssize_t r = read(slave_fd, end, BATCH);
                            long value = r;
                            ssize_t w2 = write(pipes[1], &value, sizeof value);
                            (void)w2;
                            _exit(0);
                        }
                        kids[which] = child;
                    }
                    close(pipes[1]);
                    for (int which = 0; which < 2; which++) {
                        long value = 0;
                        ssize_t r = read(pipes[0], &value, sizeof value);
                        if (r == (ssize_t)sizeof value && value > 0)
                            accounted += (int)value;
                    }
                    close(pipes[0]);
                    for (int which = 0; which < 2; which++)
                        reap(kids[which]);
                }
            }
            ssize_t rest = 0;
            for (int n = 0; n < 16; n++) {
                ssize_t r = read(slave_fd, back, BATCH * 2);
                if (r <= 0)
                    break;
                rest += r;
            }
            accounted += (int)rest;
            if (wrote != BATCH || accounted != BATCH) {
                lost = 1;
                snprintf(detail, sizeof detail,
                         "attempt %d wrote=%zd readers+rest=%d", i, wrote,
                         accounted);
            }
            if (area != MAP_FAILED)
                munmap(area, (size_t)page * 2);
            free(sent);
            free(back);
        }
        check("concurrent_short_copy_accounting", !lost, detail);
    }

    // 24. Legacy AIO on the PTY master is a blocking tty read: Linux runs
    //     master and slave through the same read_iter, so with no input the
    //     request must wait for the slave to write instead of completing
    //     early with EAGAIN from a one-shot read attempt.
    {
        aio_context_t ctx = 0;
        if (aio_setup(&ctx) != 0) {
            check("aio_master_blocks_until_slave_writes", 0, "io_setup failed");
        } else {
            char aio_buf[16] = {0};
            struct iocb cb;
            struct io_event event = {0};
            struct timespec t0, t1;
            struct write_plan plan[] = {{200, 'M'}};
            pid_t w = spawn_slave_writer(plan, 1);
            clock_gettime(CLOCK_MONOTONIC, &t0);
            long submitted = aio_submit_read(ctx, &cb, master_fd, aio_buf,
                                             sizeof aio_buf, 0xB1);
            long got = submitted == 1 ? aio_wait_one(ctx, &event) : -1;
            clock_gettime(CLOCK_MONOTONIC, &t1);
            reap(w);
            long wait_ms = elapsed_ms(&t0, &t1);
            char detail[160];
            snprintf(detail, sizeof detail,
                     "submit=%ld events=%ld res=%lld elapsed=%ldms", submitted,
                     got, (long long)event.res, wait_ms);
            check("aio_master_blocks_until_slave_writes",
                  submitted == 1 && got == 1 && event.res == 1 &&
                      aio_buf[0] == 'M' && wait_ms >= 150,
                  detail);
            syscall(SYS_io_destroy, ctx);
        }
    }

    // 25. The master side keeps the unconsumed suffix of a short copy just
    //     like the slave side (test 18): 3000 bytes queued from the slave,
    //     a request crossing into a PROT_NONE page after six writable bytes
    //     returns 6, and follow-up reads recover the remaining 2994 in
    //     order. Popping the whole batch before copying drops the suffix.
    {
        enum { TOTAL = 3000, PREFIX = 6 };
        long page = sysconf(_SC_PAGESIZE);
        char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        char *sent = malloc(TOTAL);
        char *back = malloc(TOTAL);
        if (area == MAP_FAILED || sent == NULL || back == NULL) {
            check("master_short_copy_keeps_unconsumed_input", 0,
                  "allocation failed");
        } else if (mprotect(area + page, (size_t)page, PROT_NONE) != 0) {
            check("master_short_copy_keeps_unconsumed_input", 0,
                  "mprotect failed");
        } else {
            for (int i = 0; i < TOTAL; i++)
                sent[i] = (char)('A' + i % 26);
            ssize_t wrote = 0;
            while (wrote < TOTAL) {
                ssize_t w = write(slave_fd, sent + wrote, TOTAL - wrote);
                if (w <= 0)
                    break;
                wrote += w;
            }
            usleep(100 * 1000);
            char *end = area + page - PREFIX;
            // Non-blocking master reads: a lost suffix must fail the
            // assertions, not hang the suite (the slave twin uses timed
            // reads for the same reason).
            int flags = fcntl(master_fd, F_GETFL, 0);
            fcntl(master_fd, F_SETFL, flags | O_NONBLOCK);
            ssize_t ret = read(master_fd, end, TOTAL);
            ssize_t drained = 0;
            for (int i = 0; i < 16 && drained < TOTAL - PREFIX; i++) {
                ssize_t r =
                    read(master_fd, back + drained, TOTAL - PREFIX - drained);
                if (r <= 0)
                    break;
                drained += r;
            }
            fcntl(master_fd, F_SETFL, flags);
            char detail[160];
            snprintf(detail, sizeof detail,
                     "wrote=%zd ret=%zd drained=%zd", wrote, ret, drained);
            check("master_short_copy_keeps_unconsumed_input",
                  wrote == TOTAL && ret == PREFIX && drained == TOTAL - PREFIX &&
                      memcmp(end, sent, PREFIX) == 0 &&
                      memcmp(back, sent + PREFIX, TOTAL - PREFIX) == 0,
                  detail);
        }
        if (area != MAP_FAILED)
            munmap(area, (size_t)page * 2);
        free(sent);
        free(back);
    }

    // 26. The master AIO read keeps the input on a user-copy fault exactly
    //     like the slave twin (test 22): the copy target is fully PROT_NONE,
    //     the request reports -EFAULT, and the queued bytes stay readable.
    {
        long page = sysconf(_SC_PAGESIZE);
        char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        aio_context_t ctx = 0;
        if (area == MAP_FAILED || aio_setup(&ctx) != 0) {
            check("aio_faulty_buffer_keeps_input_master", 0, "setup failed");
        } else {
            struct iocb cb;
            struct io_event event = {0};
            // Submit while the buffer is still valid and no input is queued:
            // the blocking master read waits in the worker, so the mapping
            // change below deterministically lands before the copy (same
            // choreography as the slave twin, test 22).
            long submitted =
                aio_submit_read(ctx, &cb, master_fd, area + page, 16, 0xB3);
            usleep(50 * 1000);
            int prot = mprotect(area + page, (size_t)page, PROT_NONE);
            ssize_t wrote = write(slave_fd, "HELLO", 5);
            long got = submitted == 1 ? aio_wait_one(ctx, &event) : -1;
            char back[16] = {0};
            int flags = fcntl(master_fd, F_GETFL, 0);
            fcntl(master_fd, F_SETFL, flags | O_NONBLOCK);
            ssize_t ret = read(master_fd, back, sizeof back);
            fcntl(master_fd, F_SETFL, flags);
            char detail[192];
            snprintf(detail, sizeof detail,
                     "submit=%ld prot=%d wrote=%zd events=%ld res=%lld "
                     "back=%zd",
                     submitted, prot, wrote, got, (long long)event.res, ret);
            check("aio_faulty_buffer_keeps_input_master",
                  submitted == 1 && prot == 0 && wrote == 5 && got == 1 &&
                      event.res == -EFAULT && ret == 5 &&
                      memcmp(back, "HELLO", 5) == 0,
                  detail);
        }
        if (area != MAP_FAILED)
            munmap(area, (size_t)page * 2);
        syscall(SYS_io_destroy, ctx);
    }

    // 26b. O_NONBLOCK + partial data + VMIN>0 returns the queued bytes
    //      immediately. Linux n_tty_read gates on input_available_p(tty, 0)
    //      — any readable byte — and VMIN is only the blocking completion
    //      condition, not a return threshold (review ZR233 4996683816).
    {
        if (drain(), set_cc(3, 0) != 0) {
            check("nonblock_partial_vmin3_returns_queued", 0,
                  "tcsetattr failed");
        } else {
            if (write(master_fd, "ab", 2) != 2) {
                check("nonblock_partial_vmin3_returns_queued", 0,
                      "write master failed");
            } else {
                int saved = fcntl(slave_fd, F_GETFL, 0);
                fcntl(slave_fd, F_SETFL, saved | O_NONBLOCK);
                char buf[8] = {0};
                struct timespec t0, t1;
                clock_gettime(CLOCK_MONOTONIC, &t0);
                ssize_t ret = read(slave_fd, buf, sizeof buf);
                clock_gettime(CLOCK_MONOTONIC, &t1);
                long ms = elapsed_ms(&t0, &t1);
                fcntl(slave_fd, F_SETFL, saved);
                char detail[160];
                snprintf(detail, sizeof detail,
                         "ret=%zd buf=%.2s errno=%d elapsed=%ldms (want 2, not EAGAIN)",
                         ret, buf, ret < 0 ? errno : 0, ms);
                check("nonblock_partial_vmin3_returns_queued",
                      ret == 2 && buf[0] == 0x61 && buf[1] == 0x62,
                      detail);
            }
        }
    }

    // 26c. write(2)/writev(2) requests larger than the 4 KiB session bounce
    //      buffer must submit the whole user buffer — Linux n_tty_write loops
    //      over it. The old one-shot pull returned at most 4096 for an 8192
    //      byte request (review 6462325214 row write/writev).
    if (drain(), set_cc(1, 0) != 0) {
        check("write_8192_submits_whole_buffer", 0, "tcsetattr failed");
        check("writev_8192_submits_whole_buffer", 0, "tcsetattr failed");
    } else {
        enum { TOTAL = 8192 };
        char *sent = malloc(TOTAL);
        char *back = malloc(TOTAL);
        if (!sent || !back) {
            check("write_8192_submits_whole_buffer", 0, "malloc failed");
            check("writev_8192_submits_whole_buffer", 0, "malloc failed");
        } else {
            pthread_t th;
            struct big_write_drain d = {master_fd, back, TOTAL, 0};
            ssize_t ret;
            memset(sent, 'W', TOTAL);
            memset(back, 0, TOTAL);
            if (pthread_create(&th, NULL, big_write_drainer, &d) != 0) {
                check("write_8192_submits_whole_buffer", 0,
                      "pthread_create failed");
            } else {
                ret = write(slave_fd, sent, TOTAL);
                pthread_join(th, NULL);
                char detail[160];
                snprintf(detail, sizeof detail,
                         "ret=%zd delivered=%zu (want ret=%d, delivered>=4096 "
                         "as sent prefix)",
                         ret, d.got, TOTAL);
                check("write_8192_submits_whole_buffer",
                      ret == TOTAL && d.got >= 4096 &&
                          memcmp(back, sent, d.got) == 0,
                      detail);
            }

            // writev twin: the same whole-buffer submission through the
            // iovec cursor.
            d.got = 0;
            memset(back, 0, TOTAL);
            {
                struct iovec iov[2] = {{sent, 4096}, {sent + 4096, 4096}};
                if (pthread_create(&th, NULL, big_write_drainer, &d) != 0) {
                    check("writev_8192_submits_whole_buffer", 0,
                          "pthread_create failed");
                } else {
                    ret = writev(slave_fd, iov, 2);
                    pthread_join(th, NULL);
                    char detail[160];
                    snprintf(detail, sizeof detail,
                             "ret=%zd delivered=%zu (want ret=%d, "
                             "delivered>=4096 as sent prefix)",
                             ret, d.got, TOTAL);
                    check("writev_8192_submits_whole_buffer",
                          ret == TOTAL && d.got >= 4096 &&
                              memcmp(back, sent, d.got) == 0,
                          detail);
                }
            }
        }
        free(sent);
        free(back);
    }

    // 26d. The FMODE_PREAD gate is NONSEEKABLE, not STREAM.  A Direct-opened
    //      STREAM node whose Linux counterpart is not nonseekable must NOT be
    //      rejected here -- /dev/kmsg is STREAM and Linux gives it EINVAL from
    //      its own offset policy (devkmsg_llseek), never ESPIPE (probe row 25;
    //      the EINVAL policy is a separate kmsg quirk, registered as a
    //      follow-up and out of this fix's scope).  This case used to assert
    //      ESPIPE, which pinned exactly the bug under fix (review 6508366260).
    {
        int kmsg = open("/dev/kmsg", O_RDONLY | O_NONBLOCK);
        if (kmsg < 0) {
            check("pread_kmsg_stream_is_not_espipe", 0, "open /dev/kmsg failed");
        } else {
            char buf[8] = {0};
            errno = 0;
            ssize_t r = pread(kmsg, buf, sizeof buf, 0);
            char detail[96];
            snprintf(detail, sizeof detail, "ret=%zd errno=%d (must not be ESPIPE=%d)",
                     r, errno, ESPIPE);
            check("pread_kmsg_stream_is_not_espipe",
                  !(r == -1 && errno == ESPIPE), detail);
            close(kmsg);
        }
    }

    // 26e. The PTY master is a Direct-opened pty node, but it is still a tty:
    //      Linux ptmx_open -> tty_init_dev runs nonseekable_open on the whole
    //      family, master included (probe row 7: pread on /dev/ptmx is ESPIPE).
    //      The slave rides a session and is covered by case 18; this pins the
    //      master's own node flags.
    {
        char mbuf[8] = {0};
        errno = 0;
        ssize_t r = pread(master_fd, mbuf, sizeof mbuf, 0);
        char detail[96];
        snprintf(detail, sizeof detail, "ret=%zd errno=%d (want -1, ESPIPE=%d)",
                 r, errno, ESPIPE);
        check("pread64_master_returns_espipe",
              r == -1 && errno == ESPIPE, detail);
    }

    // 27. Once the last slave fd closes, a PTY master AIO read completes
    //     with 0 (EOF). This is the last case: it closes the shared slave fd.
    {
        if (close(slave_fd) != 0) {
            check("aio_master_eof_returns_zero", 0, "close slave failed");
        } else {
            aio_context_t ctx = 0;
            if (aio_setup(&ctx) != 0) {
                check("aio_master_eof_returns_zero", 0, "io_setup failed");
            } else {
                char aio_buf[16] = {0};
                struct iocb cb;
                struct io_event event = {0};
                struct timespec t0, t1;
                clock_gettime(CLOCK_MONOTONIC, &t0);
                long submitted = aio_submit_read(ctx, &cb, master_fd, aio_buf,
                                                 sizeof aio_buf, 0xB2);
                long got = submitted == 1 ? aio_wait_one(ctx, &event) : -1;
                clock_gettime(CLOCK_MONOTONIC, &t1);
                long wait_ms = elapsed_ms(&t0, &t1);
                char detail[160];
                snprintf(detail, sizeof detail,
                         "submit=%ld events=%ld res=%lld elapsed=%ldms",
                         submitted, got, (long long)event.res, wait_ms);
                check("aio_master_eof_returns_zero",
                      submitted == 1 && got == 1 && event.res == 0, detail);
                syscall(SYS_io_destroy, ctx);
            }
        }
    }

    if (set_cc(1, 0) != 0)
        printf("test-tty-vmin-vtime: WARN could not restore termios\n");

    printf("test-tty-vmin-vtime: %s (%d failed)\n", failed ? "FAIL" : "PASS", failed);
    fflush(stdout);
    return failed ? 1 : 0;
}
