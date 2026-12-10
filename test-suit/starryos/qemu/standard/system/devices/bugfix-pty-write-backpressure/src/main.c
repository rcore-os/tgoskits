#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static int failures = 0;

static void check(int cond, const char *name, const char *detail) {
    if (cond) {
        printf("[PASS] %s\n", name);
    } else {
        fprintf(stderr, "[FAIL] %s: %s\n", name, detail);
        failures++;
    }
}

static void sleep_ms(long ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (ms % 1000) * 1000000L;
    while (nanosleep(&ts, &ts) == -1 && errno == EINTR) {
    }
}

static unsigned char pattern_byte(size_t i) {
    /* Printable ASCII avoiding control characters (0x21..0x7e). */
    return (unsigned char)(0x21 + (i % 94));
}

static int open_raw_pty(int *master_out, int *slave_out) {
    int m = posix_openpt(O_RDWR | O_NOCTTY);
    if (m < 0) return -1;
    if (grantpt(m) != 0 || unlockpt(m) != 0) {
        close(m);
        return -1;
    }
    char *name = ptsname(m);
    if (!name) {
        close(m);
        return -1;
    }
    int s = open(name, O_RDWR | O_NOCTTY);
    if (s < 0) {
        close(m);
        return -1;
    }
    struct termios t;
    if (tcgetattr(s, &t) != 0) {
        close(s);
        close(m);
        return -1;
    }
    cfmakeraw(&t);
    if (tcsetattr(s, TCSANOW, &t) != 0) {
        close(s);
        close(m);
        return -1;
    }
    *master_out = m;
    *slave_out = s;
    return 0;
}

struct reader_ctx {
    int fd;
    size_t expected;
    unsigned char *out;
    size_t got;
    int err;
};

static void *slow_reader_fn(void *arg) {
    struct reader_ctx *ctx = (struct reader_ctx *)arg;
    size_t total = 0;
    while (total < ctx->expected) {
        sleep_ms(1);
        size_t want = ctx->expected - total;
        if (want > 257) want = 257;
        struct pollfd pfd = {.fd = ctx->fd, .events = POLLIN, .revents = 0};
        int pr = poll(&pfd, 1, 5000);
        if (pr <= 0) {
            ctx->err = (pr == 0) ? ETIMEDOUT : errno;
            break;
        }
        ssize_t n = read(ctx->fd, ctx->out + total, want);
        if (n < 0) {
            if (errno == EINTR) continue;
            ctx->err = errno;
            break;
        }
        if (n == 0) break;
        total += (size_t)n;
    }
    ctx->got = total;
    return NULL;
}

/* -------------------------------------------------------------------------
 * Case 1: Large blocking write (32 KiB) from slave -> slow master reader
 * ------------------------------------------------------------------------- */
static void test_slave_blocking_large_write(void) {
    const size_t total = 32768;
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case1_slave_blocking_large_write", "open_raw_pty failed");
        return;
    }

    unsigned char *send_buf = malloc(total);
    unsigned char *recv_buf = calloc(1, total);
    for (size_t i = 0; i < total; i++) send_buf[i] = pattern_byte(i);

    struct reader_ctx ctx = {.fd = m, .expected = total, .out = recv_buf, .got = 0, .err = 0};
    pthread_t thr;
    pthread_create(&thr, NULL, slow_reader_fn, &ctx);

    ssize_t w = write(s, send_buf, total);
    int w_err = (w < 0) ? errno : 0;
    pthread_join(thr, NULL);

    int match = (w == (ssize_t)total && ctx.got == total && memcmp(send_buf, recv_buf, total) == 0);
    char msg[160];
    snprintf(msg, sizeof(msg), "w=%zd w_err=%d got=%zu r_err=%d", w, w_err, ctx.got, ctx.err);
    check(match, "case1_slave_blocking_large_write", msg);

    free(send_buf);
    free(recv_buf);
    close(s);
    close(m);
}

/* -------------------------------------------------------------------------
 * Case 2: Large blocking write (16 KiB) from master -> slow slave reader
 * ------------------------------------------------------------------------- */
static void test_master_blocking_large_write(void) {
    const size_t total = 16384;
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case2_master_blocking_large_write", "open_raw_pty failed");
        return;
    }

    unsigned char *send_buf = malloc(total);
    unsigned char *recv_buf = calloc(1, total);
    for (size_t i = 0; i < total; i++) send_buf[i] = pattern_byte(i + 7);

    struct reader_ctx ctx = {.fd = s, .expected = total, .out = recv_buf, .got = 0, .err = 0};
    pthread_t thr;
    pthread_create(&thr, NULL, slow_reader_fn, &ctx);

    ssize_t w = write(m, send_buf, total);
    int w_err = (w < 0) ? errno : 0;
    pthread_join(thr, NULL);

    int match = (w == (ssize_t)total && ctx.got == total && memcmp(send_buf, recv_buf, total) == 0);
    char msg[160];
    snprintf(msg, sizeof(msg), "w=%zd w_err=%d got=%zu r_err=%d", w, w_err, ctx.got, ctx.err);
    check(match, "case2_master_blocking_large_write", msg);

    free(send_buf);
    free(recv_buf);
    close(s);
    close(m);
}

/* -------------------------------------------------------------------------
 * Case 3: O_NONBLOCK fill -> EAGAIN, poll(POLLOUT)==0, drain -> exact match,
 *         poll(POLLOUT)==POLLOUT
 * ------------------------------------------------------------------------- */
static void test_nonblock_eagain_and_pollout(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case3_nonblock_eagain_and_pollout", "open_raw_pty failed");
        return;
    }
    fcntl(s, F_SETFL, O_NONBLOCK);
    fcntl(m, F_SETFL, O_NONBLOCK);

    const size_t cap = 65536;
    unsigned char *sent = malloc(cap);
    unsigned char *got = calloc(1, cap);
    for (size_t i = 0; i < cap; i++) sent[i] = pattern_byte(i + 13);

    size_t filled = 0;
    int saw_eagain = 0;
    struct pollfd pfd = {.fd = s, .events = POLLOUT, .revents = 0};
    while (filled < cap) {
        size_t chunk = cap - filled;
        if (chunk > 512) chunk = 512;
        ssize_t r = write(s, sent + filled, chunk);
        if (r > 0) {
            filled += (size_t)r;
            continue;
        }
        if (r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            saw_eagain = 1;
            pfd.revents = 0;
            if (poll(&pfd, 1, 20) == 0) {
                break;
            }
            /* Linux async ldisc flush freed a little more room; keep filling. */
            continue;
        }
        break;
    }

    pfd.revents = 0;
    int pr_full = poll(&pfd, 1, 20);
    short rev_full = pfd.revents;

    size_t drained = 0;
    while (drained < filled) {
        ssize_t r = read(m, got + drained, filled - drained);
        if (r <= 0) break;
        drained += (size_t)r;
    }

    pfd.revents = 0;
    int pr_after = poll(&pfd, 1, 20);
    short rev_after = pfd.revents;

    int ok = saw_eagain && filled > 0 && pr_full == 0 && rev_full == 0 &&
             drained == filled && memcmp(sent, got, filled) == 0 &&
             pr_after == 1 && (rev_after & POLLOUT) != 0;
    char msg[200];
    snprintf(msg, sizeof(msg),
             "saw_eagain=%d filled=%zu drained=%zu pr_full=%d(0x%x) pr_after=%d(0x%x)",
             saw_eagain, filled, drained, pr_full, rev_full, pr_after, rev_after);
    check(ok, "case3_nonblock_eagain_and_pollout", msg);

    free(sent);
    free(got);
    close(s);
    close(m);
}

/* -------------------------------------------------------------------------
 * Case 4: OPOST | ONLCR expansion across 4 KiB buffer boundary
 * ------------------------------------------------------------------------- */
static void test_opost_onlcr_across_boundary(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case4_opost_onlcr_across_boundary", "open_raw_pty failed");
        return;
    }
    struct termios t;
    tcgetattr(s, &t);
    t.c_oflag |= (OPOST | ONLCR);
    tcsetattr(s, TCSANOW, &t);

    /* Build 8000 bytes with '\n' every 8 bytes -> 1000 newlines -> 9000 output bytes. */
    const size_t in_len = 8000;
    const size_t out_len = 9000;
    unsigned char *in_buf = malloc(in_len);
    unsigned char *exp_buf = malloc(out_len);
    unsigned char *recv_buf = calloc(1, out_len);
    size_t oi = 0;
    for (size_t i = 0; i < in_len; i++) {
        if ((i % 8) == 7) {
            in_buf[i] = '\n';
            exp_buf[oi++] = '\r';
            exp_buf[oi++] = '\n';
        } else {
            unsigned char ch = (unsigned char)('A' + (i % 26));
            in_buf[i] = ch;
            exp_buf[oi++] = ch;
        }
    }

    struct reader_ctx ctx = {.fd = m, .expected = out_len, .out = recv_buf, .got = 0, .err = 0};
    pthread_t thr;
    pthread_create(&thr, NULL, slow_reader_fn, &ctx);

    ssize_t w = write(s, in_buf, in_len);
    int w_err = (w < 0) ? errno : 0;
    pthread_join(thr, NULL);

    int ok = (w == (ssize_t)in_len && ctx.got == out_len && memcmp(exp_buf, recv_buf, out_len) == 0);
    char msg[160];
    snprintf(msg, sizeof(msg), "w=%zd w_err=%d got=%zu/%zu r_err=%d", w, w_err, ctx.got, out_len, ctx.err);
    check(ok, "case4_opost_onlcr_across_boundary", msg);

    free(in_buf);
    free(exp_buf);
    free(recv_buf);
    close(s);
    close(m);
}

/* -------------------------------------------------------------------------
 * Case 5: Slave write returns EIO after master closes (including when blocked)
 * ------------------------------------------------------------------------- */
struct close_ctx {
    int master_fd;
    pid_t writer_pid;
    atomic_int writer_ready;
    atomic_int writer_done;
    atomic_int saw_sleeping;
};

static int proc_pid_is_sleeping(pid_t pid) {
    char path[64];
    snprintf(path, sizeof(path), "/proc/%d/status", (int)pid);
    FILE *fp = fopen(path, "r");
    if (!fp) return 0;
    char line[256];
    int sleeping = 0;
    while (fgets(line, sizeof(line), fp)) {
        if (strncmp(line, "State:", 6) == 0) {
            char *p = line + 6;
            while (*p == ' ' || *p == '\t') p++;
            if (*p == 'S') sleeping = 1;
            break;
        }
    }
    fclose(fp);
    return sleeping;
}

static void *close_when_writer_blocked_fn(void *arg) {
    struct close_ctx *ctx = (struct close_ctx *)arg;
    while (!atomic_load_explicit(&ctx->writer_ready, memory_order_acquire) &&
           !atomic_load_explicit(&ctx->writer_done, memory_order_acquire)) {
        sleep_ms(1);
    }
    for (int waited = 0; waited < 3000; waited++) {
        if (atomic_load_explicit(&ctx->writer_done, memory_order_acquire)) {
            break;
        }
        if (proc_pid_is_sleeping(ctx->writer_pid)) {
            atomic_store_explicit(&ctx->saw_sleeping, 1, memory_order_release);
            break;
        }
        sleep_ms(1);
    }
    close(ctx->master_fd);
    return NULL;
}

static void test_slave_write_eio_after_master_close(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case5_slave_write_eio_after_master_close", "open_raw_pty failed");
        return;
    }

    /* Part A: immediate write after master already closed -> EIO. */
    int m2 = -1, s2 = -1;
    if (open_raw_pty(&m2, &s2) != 0) {
        close(s);
        close(m);
        check(0, "case5_slave_write_eio_after_master_close", "open_raw_pty #2 failed");
        return;
    }
    close(m2);
    errno = 0;
    ssize_t r_closed = write(s2, "X", 1);
    int err_closed = errno;
    close(s2);

    /* Part B: fill slave until truly full, start blocking write, wait until
     * /proc/<pid>/status confirms the writer is sleeping inside write(), then
     * close master -> blocked writer must wake with EIO. */
    fcntl(s, F_SETFL, O_NONBLOCK);
    unsigned char fill[512];
    memset(fill, 'Z', sizeof(fill));
    struct pollfd pfd = {.fd = s, .events = POLLOUT, .revents = 0};
    for (int i = 0; i < 256; i++) {
        ssize_t r = write(s, fill, sizeof(fill));
        if (r > 0) continue;
        pfd.revents = 0;
        if (poll(&pfd, 1, 20) == 0) break;
    }
    fcntl(s, F_SETFL, 0); /* back to blocking */

    struct close_ctx cctx = {
        .master_fd = m,
        .writer_pid = getpid(),
        .writer_ready = 0,
        .writer_done = 0,
        .saw_sleeping = 0,
    };
    pthread_t thr;
    pthread_create(&thr, NULL, close_when_writer_blocked_fn, &cctx);

    errno = 0;
    atomic_store_explicit(&cctx.writer_ready, 1, memory_order_release);
    ssize_t r_woke = write(s, "Y", 1);
    int err_woke = errno;
    atomic_store_explicit(&cctx.writer_done, 1, memory_order_release);
    pthread_join(thr, NULL);
    close(s);

    int saw_sleeping = atomic_load_explicit(&cctx.saw_sleeping, memory_order_acquire);
    int ok = (r_closed == -1 && err_closed == EIO &&
              r_woke == -1 && err_woke == EIO && saw_sleeping == 1);
    char msg[180];
    snprintf(msg, sizeof(msg), "closed=(%zd,errno=%d) woke=(%zd,errno=%d) saw_sleeping=%d",
             r_closed, err_closed, r_woke, err_woke, saw_sleeping);
    check(ok, "case5_slave_write_eio_after_master_close", msg);
}

int main(void) {
    test_slave_blocking_large_write();
    test_master_blocking_large_write();
    test_nonblock_eagain_and_pollout();
    test_opost_onlcr_across_boundary();
    test_slave_write_eio_after_master_close();

    if (failures != 0) {
        fprintf(stderr, "FAILED: %d check(s) failed\n", failures);
        return 1;
    }
    printf("ALL PASSED\n");
    return 0;
}
