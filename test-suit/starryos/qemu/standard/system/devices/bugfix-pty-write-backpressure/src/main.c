#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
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

static int wait_child_sleeping(pid_t child, int timeout_ms) {
    for (int elapsed = 0; elapsed < timeout_ms; elapsed++) {
        int st = 0;
        if (waitpid(child, &st, WNOHANG) == child) {
            return -1; /* exited early */
        }
        if (proc_pid_is_sleeping(child)) {
            return 0;
        }
        sleep_ms(1);
    }
    return -2; /* timed out */
}

static size_t fill_fd_nonblock(int fd) {
    int old_flags = fcntl(fd, F_GETFL, 0);
    fcntl(fd, F_SETFL, old_flags | O_NONBLOCK);
    unsigned char fill[512];
    memset(fill, 'Z', sizeof(fill));
    size_t total = 0;
    struct pollfd pfd = {.fd = fd, .events = POLLOUT, .revents = 0};
    for (int i = 0; i < 256; i++) {
        ssize_t r = write(fd, fill, sizeof(fill));
        if (r > 0) {
            total += (size_t)r;
            continue;
        }
        if (r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            /* Top up any last few bytes individually. */
            for (int j = 0; j < 64; j++) {
                ssize_t b = write(fd, "Z", 1);
                if (b > 0) {
                    total += (size_t)b;
                } else {
                    break;
                }
            }
            pfd.revents = 0;
            if (poll(&pfd, 1, 20) == 0) {
                break;
            }
        } else {
            break;
        }
    }
    fcntl(fd, F_SETFL, old_flags);
    return total;
}

/* -------------------------------------------------------------------------
 * Case 6: Multiple blocked slave writers must ALL wake with EIO when the
 *         final master fd closes (verifies PollSet::wake_all on terminal close
 *         plus zero-length write returning EIO).
 * ------------------------------------------------------------------------- */
static void test_multi_blocked_writers_wake_on_master_close(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case6_multi_blocked_writers_wake_on_master_close", "open_raw_pty failed");
        return;
    }

    (void)fill_fd_nonblock(s);

    enum { NWRITERS = 3 };
    pid_t kids[NWRITERS];
    for (int i = 0; i < NWRITERS; i++) {
        pid_t pid = fork();
        if (pid < 0) {
            for (int j = 0; j < i; j++) {
                kill(kids[j], SIGKILL);
                waitpid(kids[j], NULL, 0);
            }
            close(s);
            close(m);
            check(0, "case6_multi_blocked_writers_wake_on_master_close", "fork failed");
            return;
        }
        if (pid == 0) {
            close(m); /* only parent holds the master fd */
            errno = 0;
            ssize_t rc = write(s, "M", 1);
            int err = errno;
            close(s);
            if (rc == -1 && err == EIO) {
                _exit(0);
            }
            _exit((err > 0 && err < 100) ? err : 99);
        }
        kids[i] = pid;
    }

    int all_sleeping = 1;
    for (int i = 0; i < NWRITERS; i++) {
        if (wait_child_sleeping(kids[i], 3000) != 0) {
            all_sleeping = 0;
        }
    }

    /* Final close of master: permanent terminal hangup must wake ALL 3 writers. */
    close(m);

    int ok_count = 0;
    int timed_out = 0;
    for (int i = 0; i < NWRITERS; i++) {
        int st = 0;
        int reaped = 0;
        for (int t = 0; t < 3000; t++) {
            pid_t w = waitpid(kids[i], &st, WNOHANG);
            if (w == kids[i]) {
                reaped = 1;
                if (WIFEXITED(st) && WEXITSTATUS(st) == 0) {
                    ok_count++;
                }
                break;
            }
            sleep_ms(1);
        }
        if (!reaped) {
            timed_out++;
            kill(kids[i], SIGKILL);
            waitpid(kids[i], NULL, 0);
        }
    }

    /* Also verify zero-length write after master close returns EIO. */
    errno = 0;
    ssize_t z_rc = write(s, "", 0);
    int z_err = errno;
    close(s);

    int ok = (all_sleeping && ok_count == NWRITERS && timed_out == 0 &&
              z_rc == -1 && z_err == EIO);
    char msg[200];
    snprintf(msg, sizeof(msg),
             "all_sleeping=%d woke_eio=%d/%d timed_out=%d zero=(%zd,errno=%d)",
             all_sleeping, ok_count, NWRITERS, timed_out, z_rc, z_err);
    check(ok, "case6_multi_blocked_writers_wake_on_master_close", msg);
}

/* -------------------------------------------------------------------------
 * Case 7: With OPOST | ONLCR enabled and exactly 1 byte of PTY buffer room
 *         left, general poll(POLLOUT) / epoll(EPOLLOUT) must stay ready and
 *         an ordinary 1-byte write must succeed (Linux positive-room semantics),
 *         while '\n' still requires 2 bytes atomically (EAGAIN / blocks until
 *         disabling ONLCR via tcsetattr wakes it).
 * ------------------------------------------------------------------------- */
static void test_termios_onlcr_toggle_tx_readiness(void) {
    /* First probe the PTY slave->master ring capacity on a throwaway pair. */
    int pm = -1, ps = -1;
    if (open_raw_pty(&pm, &ps) != 0) {
        check(0, "case7_termios_onlcr_toggle_tx_readiness", "probe open_raw_pty failed");
        return;
    }
    fcntl(ps, F_SETFL, O_NONBLOCK);
    size_t cap = 0;
    for (int i = 0; i < 65536; i++) {
        ssize_t w = write(ps, "A", 1);
        if (w == 1) {
            cap++;
        } else {
            break;
        }
    }
    close(ps);
    close(pm);

    if (cap < 2) {
        check(0, "case7_termios_onlcr_toggle_tx_readiness", "probed cap < 2");
        return;
    }

    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case7_termios_onlcr_toggle_tx_readiness", "open_raw_pty failed");
        return;
    }

    struct termios raw_t, onlcr_t;
    tcgetattr(s, &raw_t);
    onlcr_t = raw_t;
    onlcr_t.c_oflag |= (OPOST | ONLCR);
    tcsetattr(s, TCSANOW, &onlcr_t);

    if (cap > 4096) {
        /* Host Linux uses multi-page async flip-buffers (~18 KiB); verify
         * positive-room POLLOUT + ordinary write + ONLCR toggle cleanly. */
        struct pollfd pfd = {.fd = s, .events = POLLOUT, .revents = 0};
        int poll_ready = (poll(&pfd, 1, 0) == 1 && (pfd.revents & POLLOUT) != 0);
        ssize_t wz = write(s, "Z", 1);
        tcsetattr(m, TCSANOW, &raw_t);
        ssize_t wnl = write(s, "\n", 1);
        unsigned char out[8] = {0};
        struct pollfd mp = {.fd = m, .events = POLLIN, .revents = 0};
        (void)poll(&mp, 1, 500);
        ssize_t r = read(m, out, sizeof(out));
        close(s);
        close(m);
        char msg[160];
        snprintf(msg, sizeof(msg), "host_buf cap=%zu poll=%d wz=%zd wnl=%zd r=%zd",
                 cap, poll_ready, wz, wnl, r);
        check(poll_ready && wz == 1 && wnl == 1 && r == 2 &&
                  out[0] == 'Z' && out[1] == '\n',
              "case7_termios_onlcr_toggle_tx_readiness", msg);
        return;
    }

    /* Phase 7A: fill to exact room == 1 (cap - 1 bytes) with OPOST | ONLCR on.
     * Assert poll(POLLOUT) and epoll(EPOLLOUT) are ready, '\n' gets EAGAIN
     * (never splits \r\n), and an ordinary byte 'Z' succeeds and fills the ring. */
    fcntl(s, F_SETFL, O_NONBLOCK);
    size_t filled_a = 0;
    while (filled_a < cap - 1) {
        ssize_t w = write(s, "A", 1);
        if (w != 1) break;
        filled_a++;
    }

    struct pollfd pfd = {.fd = s, .events = POLLOUT, .revents = 0};
    int pr_1free = poll(&pfd, 1, 0);
    int pollout_1free = (pr_1free == 1 && (pfd.revents & POLLOUT) != 0);

    int epfd = epoll_create1(0);
    int ep_1free = 0;
    if (epfd >= 0) {
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLOUT;
        ev.data.fd = s;
        if (epoll_ctl(epfd, EPOLL_CTL_ADD, s, &ev) == 0) {
            struct epoll_event out_ev;
            memset(&out_ev, 0, sizeof(out_ev));
            int er = epoll_wait(epfd, &out_ev, 1, 0);
            ep_1free = (er == 1 && (out_ev.events & EPOLLOUT) != 0);
        }
        close(epfd);
    }

    errno = 0;
    ssize_t nl_nb = write(s, "\n", 1);
    int nl_nb_eagain = (nl_nb == -1 && (errno == EAGAIN || errno == EWOULDBLOCK));

    ssize_t ord_w = write(s, "Z", 1);
    pfd.revents = 0;
    int pollout_0free = (poll(&pfd, 1, 0) == 0 && pfd.revents == 0);
    errno = 0;
    ssize_t full_w = write(s, "Z", 1);
    int full_eagain = (full_w == -1 && (errno == EAGAIN || errno == EWOULDBLOCK));

    /* Verify master receives (cap - 1) 'A' bytes followed by 'Z' (no partial '\r'). */
    unsigned char *drain_a = malloc(cap + 16);
    size_t got_a = 0;
    fcntl(m, F_SETFL, O_NONBLOCK);
    while (got_a < cap + 16) {
        ssize_t r = read(m, drain_a + got_a, (cap + 16) - got_a);
        if (r <= 0) break;
        got_a += (size_t)r;
    }
    int phase_a_data = (got_a == cap && drain_a[cap - 1] == 'Z' && drain_a[cap - 2] == 'A');
    free(drain_a);
    close(s);
    close(m);

    /* Phase 7B: on a fresh pair at room == 1 with OPOST | ONLCR on, a blocking
     * write("\n", 1) sleeps (needs 2 bytes for \r\n); disabling ONLCR on master
     * wakes it and writes 1 raw '\n' byte into the last slot. */
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case7_termios_onlcr_toggle_tx_readiness", "phase7b open_raw_pty failed");
        return;
    }
    tcsetattr(s, TCSANOW, &onlcr_t);
    fcntl(s, F_SETFL, O_NONBLOCK);
    size_t filled_b = 0;
    while (filled_b < cap - 1) {
        ssize_t w = write(s, "A", 1);
        if (w != 1) break;
        filled_b++;
    }
    fcntl(s, F_SETFL, 0);

    pid_t wr_kid = fork();
    if (wr_kid == 0) {
        close(m);
        errno = 0;
        ssize_t w = write(s, "\n", 1);
        close(s);
        _exit((w == 1) ? 0 : 1);
    }
    int wr_slept = (wait_child_sleeping(wr_kid, 3000) == 0);
    tcsetattr(m, TCSANOW, &raw_t);
    int st_wr = 0;
    waitpid(wr_kid, &st_wr, 0);
    int wr_ok = (wr_slept && WIFEXITED(st_wr) && WEXITSTATUS(st_wr) == 0);

    unsigned char *drain_b = malloc(cap + 16);
    size_t got_b = 0;
    fcntl(m, F_SETFL, O_NONBLOCK);
    while (got_b < cap + 16) {
        ssize_t r = read(m, drain_b + got_b, (cap + 16) - got_b);
        if (r <= 0) break;
        got_b += (size_t)r;
    }
    int tail_ok = (got_b == cap && drain_b[cap - 1] == '\n' && drain_b[cap - 2] == 'A');
    free(drain_b);
    close(s);
    close(m);

    int ok = (filled_a == cap - 1 && pollout_1free && ep_1free &&
              nl_nb_eagain && ord_w == 1 && pollout_0free && full_eagain &&
              phase_a_data && filled_b == cap - 1 && wr_ok && tail_ok);
    char msg[260];
    snprintf(msg, sizeof(msg),
             "cap=%zu poll1=%d ep1=%d nl_eagain=%d ord_w=%zd poll0=%d full_eagain=%d data_a=%d wr_ok=%d(slept=%d) tail_b=%d",
             cap, pollout_1free, ep_1free, nl_nb_eagain, ord_w, pollout_0free,
             full_eagain, phase_a_data, wr_ok, wr_slept, tail_ok);
    check(ok, "case7_termios_onlcr_toggle_tx_readiness", msg);
}

/* -------------------------------------------------------------------------
 * Case 8: Blocking large write interrupted by a signal after partial progress
 *         must return the committed byte count (not -1/EINTR) with exact data.
 * ------------------------------------------------------------------------- */
static atomic_int g_sig_hits = 0;

static void usr1_interrupt_handler(int sig) {
    (void)sig;
    atomic_fetch_add_explicit(&g_sig_hits, 1, memory_order_acq_rel);
}

struct partial_report {
    ssize_t written;
    int err;
    int sig_hits;
};

static void test_partial_write_eintr_preserves_progress(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case8_partial_write_eintr_preserves_progress", "open_raw_pty failed");
        return;
    }

    int pfd[2];
    if (pipe(pfd) != 0) {
        close(s);
        close(m);
        check(0, "case8_partial_write_eintr_preserves_progress", "pipe failed");
        return;
    }

    /* 32 KiB exceeds both StarryOS 4 KiB and Linux ~18 KiB PTY buffers so a
     * single blocking write commits a partial prefix then blocks. */
    const size_t total = 32768;
    unsigned char *send_buf = malloc(total);
    for (size_t i = 0; i < total; i++) send_buf[i] = pattern_byte(i + 13);

    pid_t child = fork();
    if (child < 0) {
        free(send_buf);
        close(pfd[0]);
        close(pfd[1]);
        close(s);
        close(m);
        check(0, "case8_partial_write_eintr_preserves_progress", "fork failed");
        return;
    }

    if (child == 0) {
        close(pfd[0]);
        close(m);
        atomic_store(&g_sig_hits, 0);
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_handler = usr1_interrupt_handler;
        sa.sa_flags = 0; /* intentionally no SA_RESTART */
        sigaction(SIGUSR1, &sa, NULL);

        errno = 0;
        ssize_t w = write(s, send_buf, total);
        int err = (w < 0) ? errno : 0;
        struct partial_report rep = {
            .written = w,
            .err = err,
            .sig_hits = atomic_load(&g_sig_hits),
        };
        if (write(pfd[1], &rep, sizeof(rep)) != (ssize_t)sizeof(rep)) _exit(2);
        close(pfd[1]);
        close(s);
        _exit(0);
    }

    close(pfd[1]);
    /* Wait until child has written some bytes (master POLLIN) AND is sleeping
     * on the remainder (/proc/<child>/status State: S). */
    struct pollfd mpfd = {.fd = m, .events = POLLIN, .revents = 0};
    int master_ready = (poll(&mpfd, 1, 3000) == 1 && (mpfd.revents & POLLIN) != 0);
    int child_slept = (wait_child_sleeping(child, 3000) == 0);

    kill(child, SIGUSR1);

    struct partial_report rep = {.written = -2, .err = -1, .sig_hits = 0};
    ssize_t rr = read(pfd[0], &rep, sizeof(rep));
    close(pfd[0]);
    int st = 0;
    waitpid(child, &st, 0);

    size_t got = 0;
    unsigned char *recv_buf = calloc(1, total);
    if (rep.written > 0 && (size_t)rep.written <= total) {
        fcntl(m, F_SETFL, O_NONBLOCK);
        while (got < (size_t)rep.written) {
            ssize_t n = read(m, recv_buf + got, (size_t)rep.written - got);
            if (n <= 0) break;
            got += (size_t)n;
        }
    }

    int data_ok = (rep.written > 0 && (size_t)rep.written < total &&
                   got == (size_t)rep.written &&
                   memcmp(send_buf, recv_buf, got) == 0);
    int ok = (master_ready && child_slept && rr == (ssize_t)sizeof(rep) &&
              rep.sig_hits == 1 && data_ok);
    char msg[220];
    snprintf(msg, sizeof(msg),
             "m_ready=%d slept=%d w=%zd err=%d sig=%d got=%zu data_ok=%d",
             master_ready, child_slept, rep.written, rep.err, rep.sig_hits, got, data_ok);
    check(ok, "case8_partial_write_eintr_preserves_progress", msg);

    free(send_buf);
    free(recv_buf);
    close(s);
    close(m);
}

/*
 * Case 9: Concurrent large blocking writes on the same PTY slave are serialized
 * (Linux tty_write_lock semantics) so payloads never interleave mid-write across
 * multi-chunk backpressure waits.
 */
static void test_concurrent_large_writes_serialized(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) < 0) {
        check(0, "case9_concurrent_large_writes_serialized", "open_raw_pty failed");
        return;
    }

    const size_t chunk_len = 32768;
    const size_t total = chunk_len * 2;
    unsigned char *buf_a = malloc(chunk_len);
    unsigned char *buf_b = malloc(chunk_len);
    unsigned char *recv_buf = calloc(1, total);
    if (!buf_a || !buf_b || !recv_buf) {
        free(buf_a);
        free(buf_b);
        free(recv_buf);
        close(s);
        close(m);
        check(0, "case9_concurrent_large_writes_serialized", "malloc failed");
        return;
    }
    memset(buf_a, 'A', chunk_len);
    memset(buf_b, 'B', chunk_len);

    int rep_a[2], rep_b[2];
    if (pipe(rep_a) < 0 || pipe(rep_b) < 0) {
        free(buf_a);
        free(buf_b);
        free(recv_buf);
        close(s);
        close(m);
        check(0, "case9_concurrent_large_writes_serialized", "pipe failed");
        return;
    }

    pid_t ca = fork();
    if (ca == 0) {
        close(m);
        close(rep_a[0]);
        close(rep_b[0]);
        close(rep_b[1]);
        ssize_t w = write(s, buf_a, chunk_len);
        if (write(rep_a[1], &w, sizeof(w)) != (ssize_t)sizeof(w)) _exit(2);
        close(rep_a[1]);
        close(s);
        _exit(0);
    }

    /* Wait until writer A has started committing data and is blocked mid-write. */
    struct pollfd mpfd = {.fd = m, .events = POLLIN, .revents = 0};
    int a_started = (poll(&mpfd, 1, 3000) == 1 && (mpfd.revents & POLLIN) != 0);
    int a_slept = (wait_child_sleeping(ca, 3000) == 0);

    pid_t cb = fork();
    if (cb == 0) {
        close(m);
        close(rep_a[0]);
        close(rep_a[1]);
        close(rep_b[0]);
        ssize_t w = write(s, buf_b, chunk_len);
        if (write(rep_b[1], &w, sizeof(w)) != (ssize_t)sizeof(w)) _exit(2);
        close(rep_b[1]);
        close(s);
        _exit(0);
    }

    close(rep_a[1]);
    close(rep_b[1]);

    /* Wait until writer B is also sleeping on the same slave write path. */
    int b_slept = (wait_child_sleeping(cb, 3000) == 0);

    /* Drain master in small 512-byte chunks to trigger many TX wakeups while
     * both writers are active. */
    size_t got = 0;
    int read_ok = 1;
    while (got < total) {
        struct pollfd pfd = {.fd = m, .events = POLLIN, .revents = 0};
        int pr = poll(&pfd, 1, 5000);
        if (pr <= 0) {
            read_ok = 0;
            break;
        }
        size_t want = total - got;
        if (want > 512) want = 512;
        ssize_t n = read(m, recv_buf + got, want);
        if (n <= 0) {
            read_ok = 0;
            break;
        }
        got += (size_t)n;
    }

    ssize_t wa = -1, wb = -1;
    ssize_t rra = read(rep_a[0], &wa, sizeof(wa));
    ssize_t rrb = read(rep_b[0], &wb, sizeof(wb));
    close(rep_a[0]);
    close(rep_b[0]);
    int sta = 0, stb = 0;
    waitpid(ca, &sta, 0);
    waitpid(cb, &stb, 0);

    int ab_order = (got == total &&
                    memcmp(recv_buf, buf_a, chunk_len) == 0 &&
                    memcmp(recv_buf + chunk_len, buf_b, chunk_len) == 0);
    int ba_order = (got == total &&
                    memcmp(recv_buf, buf_b, chunk_len) == 0 &&
                    memcmp(recv_buf + chunk_len, buf_a, chunk_len) == 0);
    int contiguous = (ab_order || ba_order);
    int ok = (a_started && a_slept && b_slept && read_ok &&
              rra == (ssize_t)sizeof(wa) && rrb == (ssize_t)sizeof(wb) &&
              wa == (ssize_t)chunk_len && wb == (ssize_t)chunk_len &&
              contiguous);
    char msg[240];
    snprintf(msg, sizeof(msg),
             "a_start=%d a_sleep=%d b_sleep=%d read_ok=%d got=%zu wa=%zd wb=%zd contiguous=%d",
             a_started, a_slept, b_slept, read_ok, got, wa, wb, contiguous);
    check(ok, "case9_concurrent_large_writes_serialized", msg);

    free(buf_a);
    free(buf_b);
    free(recv_buf);
    close(s);
    close(m);
}

/*
 * Case 10: ioctl(TCFLSH, TCOFLUSH / TCIOFLUSH) on a full PTY with an active TX
 * poll waiter discards queued output and notifies TX readiness without
 * re-entrant lock deadlock on producer or ldisc locks.
 */
static void test_tcoflush_wakes_blocked_writer(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) < 0) {
        check(0, "case10_tcoflush_wakes_blocked_writer", "open_raw_pty failed");
        return;
    }

    /* Fill slave -> master buffer completely using non-blocking writes. */
    int sflags = fcntl(s, F_GETFL);
    fcntl(s, F_SETFL, sflags | O_NONBLOCK);
    unsigned char fill[1024];
    memset(fill, 'F', sizeof(fill));
    size_t filled = 0;
    for (int i = 0; i < 256; i++) {
        ssize_t n = write(s, fill, sizeof(fill));
        if (n > 0) {
            filled += (size_t)n;
        } else if (errno == EAGAIN) {
            break;
        } else {
            break;
        }
    }

    struct pollfd spfd = {.fd = s, .events = POLLOUT, .revents = 0};
    int full_before = (poll(&spfd, 1, 0) == 0);

    int rep_pipe[2];
    if (pipe(rep_pipe) < 0) {
        close(s);
        close(m);
        check(0, "case10_tcoflush_wakes_blocked_writer", "pipe failed");
        return;
    }

    /* Register an active poll(POLLOUT) waiter on slave before TCOFLUSH so the
     * wake path re-enters Tty::poll (ldisc + producer) concurrently. */
    pid_t child = fork();
    if (child == 0) {
        close(m);
        close(rep_pipe[0]);
        struct pollfd cpfd = {.fd = s, .events = POLLOUT, .revents = 0};
        int pr = poll(&cpfd, 1, 400);
        int res = (pr == 1 && (cpfd.revents & POLLOUT) != 0) ? 1 : 0;
        if (write(rep_pipe[1], &res, sizeof(res)) != (ssize_t)sizeof(res)) _exit(2);
        close(rep_pipe[1]);
        close(s);
        _exit(0);
    }
    close(rep_pipe[1]);

    int child_slept = (wait_child_sleeping(child, 3000) == 0);

    /* Flush slave output queue (TCOFLUSH), then exercise master TCIOFLUSH too. */
    int fl_s = ioctl(s, TCFLSH, TCOFLUSH);
    int fl_m = ioctl(m, TCFLSH, TCIOFLUSH);

    int child_poll_ok = 0;
    struct pollfd rpfd = {.fd = rep_pipe[0], .events = POLLIN, .revents = 0};
    int woke = (poll(&rpfd, 1, 3000) == 1 && (rpfd.revents & POLLIN) != 0);
    if (woke) {
        if (read(rep_pipe[0], &child_poll_ok, sizeof(child_poll_ok)) !=
            (ssize_t)sizeof(child_poll_ok)) {
            child_poll_ok = 0;
        }
    } else {
        kill(child, SIGKILL);
    }
    close(rep_pipe[0]);
    int st = 0;
    waitpid(child, &st, 0);

    spfd.revents = 0;
    int ready_after = (poll(&spfd, 1, 0) == 1 && (spfd.revents & POLLOUT) != 0);

    const char *marker = "FLUSH_OK";
    const size_t marker_len = 8;
    ssize_t w_res = write(s, marker, marker_len);

    /* Drain master until marker bytes appear at the tail. */
    unsigned char mbuf[4096];
    unsigned char tail[8];
    memset(tail, 0, sizeof(tail));
    size_t tail_len = 0;
    size_t mgot = 0;
    fcntl(m, F_SETFL, O_NONBLOCK);
    for (;;) {
        struct pollfd mpfd = {.fd = m, .events = POLLIN, .revents = 0};
        if (poll(&mpfd, 1, 500) <= 0) break;
        ssize_t n = read(m, mbuf, sizeof(mbuf));
        if (n <= 0) break;
        mgot += (size_t)n;
        if ((size_t)n >= marker_len) {
            memcpy(tail, mbuf + n - marker_len, marker_len);
            tail_len = marker_len;
        } else {
            size_t keep = (tail_len + (size_t)n > marker_len)
                              ? (marker_len - (size_t)n)
                              : tail_len;
            memmove(tail, tail + (tail_len - keep), keep);
            memcpy(tail + keep, mbuf, (size_t)n);
            tail_len = keep + (size_t)n;
        }
        if (tail_len == marker_len && memcmp(tail, marker, marker_len) == 0) {
            break;
        }
    }
    int got_marker = (tail_len == marker_len && memcmp(tail, marker, marker_len) == 0);
    int ok = (filled > 0 && full_before && child_slept && fl_s == 0 && fl_m == 0 &&
              woke && child_poll_ok && ready_after &&
              w_res == (ssize_t)marker_len && got_marker);
    char msg[240];
    snprintf(msg, sizeof(msg),
             "filled=%zu full=%d slept=%d fl_s=%d fl_m=%d woke=%d cpoll=%d ready=%d w=%zd mgot=%zu marker=%d",
             filled, full_before, child_slept, fl_s, fl_m, woke, child_poll_ok,
             ready_after, w_res, mgot, got_marker);
    check(ok, "case10_tcoflush_tx_readiness", msg);

    close(s);
    close(m);
}

/*
 * Case 11: Closing the last PTY master fd causes slave poll() and epoll_wait()
 * (including a blocked waiter registered with events=0 for hangup-only) to
 * wake up and report POLLHUP / EPOLLHUP, matching Linux TTY_OTHER_CLOSED.
 */
static void test_master_close_reports_pollhup(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) < 0) {
        check(0, "case11_master_close_reports_pollhup", "open_raw_pty failed");
        return;
    }

    /* Before master closes, neither poll(events=0) nor epoll(EPOLLIN) sees HUP. */
    struct pollfd pre_pfd = {.fd = s, .events = 0, .revents = 0};
    int pre_poll_ok = (poll(&pre_pfd, 1, 0) == 0 && pre_pfd.revents == 0);

    int epfd = epoll_create1(0);
    if (epfd < 0) {
        close(s);
        close(m);
        check(0, "case11_master_close_reports_pollhup", "epoll_create1 failed");
        return;
    }
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = EPOLLIN;
    ev.data.fd = s;
    int ep_add_ok = (epoll_ctl(epfd, EPOLL_CTL_ADD, s, &ev) == 0);
    struct epoll_event pre_ev;
    int pre_ep_ok = (epoll_wait(epfd, &pre_ev, 1, 0) == 0);

    int rep_pipe[2];
    if (pipe(rep_pipe) < 0) {
        close(epfd);
        close(s);
        close(m);
        check(0, "case11_master_close_reports_pollhup", "pipe failed");
        return;
    }

    /* Block a child in poll(s, events=0, 3000) to verify hangup-only wake + POLLHUP. */
    pid_t child = fork();
    if (child == 0) {
        close(m);
        close(epfd);
        close(rep_pipe[0]);
        struct pollfd cpfd = {.fd = s, .events = 0, .revents = 0};
        int pr = poll(&cpfd, 1, 3000);
        int res[2] = {pr, (int)cpfd.revents};
        if (write(rep_pipe[1], res, sizeof(res)) != (ssize_t)sizeof(res)) _exit(2);
        close(rep_pipe[1]);
        close(s);
        _exit(0);
    }
    close(rep_pipe[1]);

    int child_slept = (wait_child_sleeping(child, 3000) == 0);

    /* Final master close: must wake blocked poll waiter and publish POLLHUP/EPOLLHUP. */
    close(m);
    m = -1;

    int child_res[2] = {-1, 0};
    struct pollfd rpfd = {.fd = rep_pipe[0], .events = POLLIN, .revents = 0};
    int child_woke = (poll(&rpfd, 1, 3000) == 1 && (rpfd.revents & POLLIN) != 0);
    if (child_woke) {
        if (read(rep_pipe[0], child_res, sizeof(child_res)) != (ssize_t)sizeof(child_res)) {
            child_res[0] = -2;
        }
    } else {
        kill(child, SIGKILL);
    }
    close(rep_pipe[0]);
    int st = 0;
    waitpid(child, &st, 0);

    /* Re-query poll(POLLIN|POLLOUT) and epoll_wait after master close. */
    struct pollfd post_pfd = {.fd = s, .events = POLLIN | POLLOUT, .revents = 0};
    int post_poll_rc = poll(&post_pfd, 1, 0);
    int post_poll_hup = (post_poll_rc == 1 && (post_pfd.revents & POLLHUP) != 0);

    struct epoll_event post_ev;
    memset(&post_ev, 0, sizeof(post_ev));
    int post_ep_rc = epoll_wait(epfd, &post_ev, 1, 1000);
    int post_ep_hup = (post_ep_rc == 1 && (post_ev.events & EPOLLHUP) != 0);

    int child_hup = (child_woke && child_res[0] == 1 && (child_res[1] & POLLHUP) != 0);
    int ok = (pre_poll_ok && ep_add_ok && pre_ep_ok && child_slept &&
              child_hup && post_poll_hup && post_ep_hup);
    char msg[240];
    snprintf(msg, sizeof(msg),
             "pre=(%d,%d,%d) slept=%d child=(%d,%d,0x%x) poll=(%d,0x%x) epoll=(%d,0x%x)",
             pre_poll_ok, ep_add_ok, pre_ep_ok, child_slept,
             child_woke, child_res[0], child_res[1],
             post_poll_rc, post_pfd.revents, post_ep_rc, post_ev.events);
    check(ok, "case11_master_close_reports_pollhup", msg);

    close(epfd);
    close(s);
}


/*
 * Case 12: When a blocking PTY writer holds the unified stream write mutex
 * (blocked on a full buffer) and two additional writers queue behind it,
 * cancelling the first queued waiter with a caught signal must abort it with
 * EINTR without stranding the next waiter once the holder drains and exits.
 */
static void test_write_lock_signal_cancel_next_waiter_proceeds(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) < 0) {
        check(0, "case12_write_lock_signal_cancel_next_waiter", "open_raw_pty failed");
        return;
    }

    size_t filled = fill_fd_nonblock(s);
    int w2_pipe[2], w3_pipe[2];
    if (pipe(w2_pipe) < 0 || pipe(w3_pipe) < 0) {
        close(s);
        close(m);
        check(0, "case12_write_lock_signal_cancel_next_waiter", "pipe failed");
        return;
    }

    const size_t holder_len = 4096;
    const char *next_msg = "NEXT_OK!";
    const size_t next_len = 8;

    fflush(stdout);

    /* Writer 1 (holder): acquires write_lock and blocks on the full PTY buffer. */
    pid_t w1 = fork();
    if (w1 == 0) {
        close(m);
        close(w2_pipe[0]);
        close(w2_pipe[1]);
        close(w3_pipe[0]);
        close(w3_pipe[1]);
        unsigned char *buf = malloc(holder_len);
        if (!buf) _exit(2);
        memset(buf, 'A', holder_len);
        ssize_t n = write(s, buf, holder_len);
        free(buf);
        close(s);
        _exit(n == (ssize_t)holder_len ? 0 : 1);
    }

    int w1_slept = (wait_child_sleeping(w1, 3000) == 0);

    /* Writer 2 (cancelled waiter): blocks waiting for write_lock, then gets SIGUSR1. */
    pid_t w2 = fork();
    if (w2 == 0) {
        close(m);
        close(w2_pipe[0]);
        close(w3_pipe[0]);
        close(w3_pipe[1]);
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_handler = usr1_interrupt_handler;
        sa.sa_flags = 0; /* no SA_RESTART */
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGUSR1, &sa, NULL) != 0) _exit(2);

        const char *cancelled_msg = "CANCELLED";
        ssize_t n = write(s, cancelled_msg, 9);
        int res[2] = {(int)n, (n < 0) ? errno : 0};
        if (write(w2_pipe[1], res, sizeof(res)) != (ssize_t)sizeof(res)) _exit(3);
        close(w2_pipe[1]);
        close(s);
        _exit(0);
    }
    close(w2_pipe[1]);

    int w2_slept = (wait_child_sleeping(w2, 3000) == 0);

    /* Writer 3 (next waiter): queues behind Writer 2 on write_lock. */
    pid_t w3 = fork();
    if (w3 == 0) {
        close(m);
        close(w2_pipe[0]);
        close(w3_pipe[0]);
        ssize_t n = write(s, next_msg, next_len);
        int res[2] = {(int)n, (n < 0) ? errno : 0};
        if (write(w3_pipe[1], res, sizeof(res)) != (ssize_t)sizeof(res)) _exit(2);
        close(w3_pipe[1]);
        close(s);
        _exit(0);
    }
    close(w3_pipe[1]);

    int w3_slept = (wait_child_sleeping(w3, 3000) == 0);

    /* Cancel Writer 2 while Writer 1 still holds the write lock. */
    kill(w2, SIGUSR1);

    int w2_res[2] = {-99, 0};
    struct pollfd p2 = {.fd = w2_pipe[0], .events = POLLIN, .revents = 0};
    int w2_woke = (poll(&p2, 1, 3000) == 1 && (p2.revents & POLLIN) != 0);
    if (w2_woke) {
        if (read(w2_pipe[0], w2_res, sizeof(w2_res)) != (ssize_t)sizeof(w2_res)) {
            w2_res[0] = -98;
        }
    } else {
        kill(w2, SIGKILL);
    }
    close(w2_pipe[0]);
    int st2 = 0;
    waitpid(w2, &st2, 0);

    /* Now drain master so Writer 1 completes and hands off the mutex to Writer 3. */
    const size_t expected_total = filled + holder_len + next_len;
    unsigned char *drained = calloc(1, expected_total + 64);
    size_t got = 0;
    fcntl(m, F_SETFL, O_NONBLOCK);
    int w1_done = 0, w3_done = 0;
    int st1 = 0, st3 = 0;
    for (int iter = 0; iter < 600 && (got < expected_total || !w1_done || !w3_done); iter++) {
        if (!w1_done && waitpid(w1, &st1, WNOHANG) == w1) w1_done = 1;
        if (!w3_done && waitpid(w3, &st3, WNOHANG) == w3) w3_done = 1;
        struct pollfd mp = {.fd = m, .events = POLLIN, .revents = 0};
        if (poll(&mp, 1, 10) > 0 && (mp.revents & POLLIN)) {
            unsigned char tmp[2048];
            ssize_t r = read(m, tmp, sizeof(tmp));
            if (r > 0) {
                size_t copy = (size_t)r;
                if (got + copy <= expected_total + 64) {
                    memcpy(drained + got, tmp, copy);
                }
                got += copy;
            }
        }
    }
    if (!w1_done) {
        kill(w1, SIGKILL);
        waitpid(w1, &st1, 0);
    }
    if (!w3_done) {
        kill(w3, SIGKILL);
        waitpid(w3, &st3, 0);
    }

    int w3_res[2] = {-99, 0};
    struct pollfd p3 = {.fd = w3_pipe[0], .events = POLLIN, .revents = 0};
    int w3_reported = (poll(&p3, 1, 1000) == 1 && (p3.revents & POLLIN) != 0);
    if (w3_reported) {
        if (read(w3_pipe[0], w3_res, sizeof(w3_res)) != (ssize_t)sizeof(w3_res)) {
            w3_res[0] = -98;
        }
    }
    close(w3_pipe[0]);

    int w2_eintr = (w2_woke && w2_res[0] == -1 && w2_res[1] == EINTR);
    int w1_ok = (w1_done && WIFEXITED(st1) && WEXITSTATUS(st1) == 0);
    int w3_ok = (w3_done && WIFEXITED(st3) && WEXITSTATUS(st3) == 0 &&
                 w3_reported && w3_res[0] == (int)next_len && w3_res[1] == 0);

    int data_ok = 0;
    if (got == expected_total) {
        data_ok = 1;
        for (size_t i = 0; i < holder_len; i++) {
            if (drained[filled + i] != 'A') {
                data_ok = 0;
                break;
            }
        }
        if (data_ok && memcmp(drained + filled + holder_len, next_msg, next_len) != 0) {
            data_ok = 0;
        }
    }

    int ok = (filled > 0 && w1_slept && w2_slept && w3_slept &&
              w2_eintr && w1_ok && w3_ok && data_ok);
    char msg[260];
    snprintf(msg, sizeof(msg),
             "filled=%zu slept=(%d,%d,%d) w2=(%d,%d,%d) w1_ok=%d w3=(%d,%d,%d) got=%zu/%zu data=%d",
             filled, w1_slept, w2_slept, w3_slept,
             w2_woke, w2_res[0], w2_res[1],
             w1_ok, w3_ok, w3_res[0], w3_res[1],
             got, expected_total, data_ok);
    check(ok, "case12_write_lock_signal_cancel_next_waiter", msg);

    free(drained);
    close(s);
    close(m);
}

/*
 * Case 13: While a blocked write holds `write_lock` (e.g. an `OPOST|ONLCR`
 * newline write blocked with 1 byte still free in the PTY buffer), `poll(POLLOUT)`
 * must suppress `POLLOUT` (matching Linux `!tty_is_writelocked`) so event loops
 * do not spin on `EAGAIN`, and must become ready again once `write_lock` drops.
 */
static void test_pollout_suppressed_while_write_locked(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case13_pollout_suppressed_while_write_locked", "open_raw_pty failed");
        return;
    }

    struct termios tio;
    if (tcgetattr(s, &tio) != 0) {
        close(s);
        close(m);
        check(0, "case13_pollout_suppressed_while_write_locked", "tcgetattr failed");
        return;
    }
    tio.c_oflag |= (OPOST | ONLCR);
    if (tcsetattr(s, TCSANOW, &tio) != 0) {
        close(s);
        close(m);
        check(0, "case13_pollout_suppressed_while_write_locked", "tcsetattr failed");
        return;
    }

    /* Fill slave->master buffer completely using an independent O_NONBLOCK fd
     * so `s` stays blocking for the holder child, then drain 1 byte (room == 1). */
    const char *sname = ptsname(m);
    int s_nb = sname ? open(sname, O_RDWR | O_NOCTTY | O_NONBLOCK) : -1;
    if (s_nb < 0) {
        close(s);
        close(m);
        check(0, "case13_pollout_suppressed_while_write_locked", "open O_NONBLOCK slave failed");
        return;
    }
    size_t filled = fill_fd_nonblock(s);
    unsigned char one = 0;
    ssize_t drained1 = read(m, &one, 1);

    /* Spawn a blocking writer of 32 KiB of '\n':
     * - On StarryOS (4 KiB ring), room == 1 < 2 needed for OPOST|ONLCR "\r\n",
     *   so the writer acquires `write_lock` and blocks with 1 byte still free.
     * - On Linux (larger flip buffer), 32 KiB exceeds buffer capacity so the
     *   writer still holds `atomic_write_lock` and blocks cleanly. */
    const size_t nl_len = 32768;
    unsigned char *nl_buf = malloc(nl_len);
    if (!nl_buf) {
        close(s_nb);
        close(s);
        close(m);
        check(0, "case13_pollout_suppressed_while_write_locked", "malloc failed");
        return;
    }
    memset(nl_buf, '\n', nl_len);

    pid_t holder = fork();
    if (holder < 0) {
        free(nl_buf);
        close(s_nb);
        close(s);
        close(m);
        check(0, "case13_pollout_suppressed_while_write_locked", "fork failed");
        return;
    }
    if (holder == 0) {
        close(m);
        close(s_nb);
        ssize_t w = write(s, nl_buf, nl_len);
        free(nl_buf);
        close(s);
        _exit(w == (ssize_t)nl_len ? 0 : 2);
    }
    free(nl_buf);

    int holder_slept = (wait_child_sleeping(holder, 3000) == 0);

    /* With write_lock held, poll(POLLOUT) must NOT report ready, and a
     * non-blocking write must consistently fail with EAGAIN. */
    struct pollfd pfd = {.fd = s_nb, .events = POLLOUT, .revents = 0};
    int poll_locked = poll(&pfd, 1, 0);
    errno = 0;
    ssize_t nb_w = write(s_nb, "x", 1);
    int nb_err = errno;

    /* Drain master until holder finishes all 32 KiB of '\n' and releases write_lock. */
    fcntl(m, F_SETFL, O_NONBLOCK);
    unsigned char sink[1024];
    size_t drained_more = 0;
    int st = 0;
    int holder_done = 0;
    for (int i = 0; i < 500; i++) {
        for (;;) {
            ssize_t r = read(m, sink, sizeof(sink));
            if (r <= 0) break;
            drained_more += (size_t)r;
        }
        pid_t r = waitpid(holder, &st, WNOHANG);
        if (r == holder) {
            holder_done = 1;
            break;
        }
        usleep(10000);
    }
    /* Drain any final bytes still buffered after holder exits. */
    for (;;) {
        ssize_t r = read(m, sink, sizeof(sink));
        if (r <= 0) break;
        drained_more += (size_t)r;
    }
    if (!holder_done) {
        kill(holder, SIGKILL);
        waitpid(holder, &st, 0);
    }

    /* Once write_lock is released and buffer has room, poll(POLLOUT) must succeed. */
    pfd.revents = 0;
    int poll_unlocked = poll(&pfd, 1, 2000);
    int poll_unlocked_ok = (poll_unlocked == 1 && (pfd.revents & POLLOUT) != 0);

    int ok = (filled > 0 && drained1 == 1 && holder_slept &&
              poll_locked == 0 &&
              nb_w == -1 && (nb_err == EAGAIN || nb_err == EWOULDBLOCK) &&
              drained_more > 0 && holder_done && WIFEXITED(st) && WEXITSTATUS(st) == 0 &&
              poll_unlocked_ok);
    char msg[240];
    snprintf(msg, sizeof(msg),
             "filled=%zu d1=%zd slept=%d poll_locked=%d nb=(%zd,%d) d2=%zu done=%d poll_unlocked=(%d,0x%x)",
             filled, drained1, holder_slept, poll_locked, nb_w, nb_err,
             drained_more, holder_done, poll_unlocked, pfd.revents);
    check(ok, "case13_pollout_suppressed_while_write_locked", msg);

    close(s_nb);
    close(s);
    close(m);
}

/* Case 14: ECHO backpressure wakes ldisc echo worker when master drains output.
 * With slave->master completely full and ECHO enabled (non-canonical mode),
 * master sends a marker; once slave reports POLLIN (input processed and echo
 * queued), master only drains the filler without reading slave, sending new
 * input, or toggling termios. The full marker must arrive on master once without
 * duplication. */
static void test_echo_backpressure_wakes_on_master_drain(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case14_echo_backpressure_wakes_on_master_drain", "open_raw_pty failed");
        return;
    }

    struct termios tio;
    if (tcgetattr(s, &tio) != 0) {
        close(s);
        close(m);
        check(0, "case14_echo_backpressure_wakes_on_master_drain", "tcgetattr failed");
        return;
    }
    /* Non-canonical mode with ECHO enabled; keep OPOST off for 1:1 byte counting. */
    tio.c_lflag &= ~(tcflag_t)ICANON;
    tio.c_lflag |= (tcflag_t)ECHO;
    tio.c_oflag &= ~(tcflag_t)(OPOST | ONLCR);
    tio.c_cc[VMIN] = 1;
    tio.c_cc[VTIME] = 0;
    if (tcsetattr(s, TCSANOW, &tio) != 0) {
        close(s);
        close(m);
        check(0, "case14_echo_backpressure_wakes_on_master_drain", "tcsetattr failed");
        return;
    }

    /* Fill slave->master output buffer completely using an independent O_NONBLOCK fd. */
    const char *sname = ptsname(m);
    int s_nb = sname ? open(sname, O_RDWR | O_NOCTTY | O_NONBLOCK) : -1;
    if (s_nb < 0) {
        close(s);
        close(m);
        check(0, "case14_echo_backpressure_wakes_on_master_drain", "open O_NONBLOCK slave failed");
        return;
    }
    size_t filled = fill_fd_nonblock(s_nb);
    close(s_nb);

    const char *marker = "ECHO_BACKPRESSURE_MARKER_9876543210";
    size_t marker_len = strlen(marker);
    ssize_t sent = write(m, marker, marker_len);

    /* Wait for slave to report POLLIN, confirming the ldisc processed the input
     * and queued its echo while slave->master had zero room. Do NOT read slave,
     * send more input, or touch termios after this point. */
    struct pollfd spfd = {.fd = s, .events = POLLIN, .revents = 0};
    int slave_ready = poll(&spfd, 1, 3000);
    int slave_has_in = (slave_ready == 1 && (spfd.revents & POLLIN) != 0);

    /* Drain the exact filler from master, then read the pending echo marker. */
    size_t filler_left = filled;
    unsigned char tmp[1024];
    int drain_ok = 1;
    while (filler_left > 0) {
        struct pollfd mpfd = {.fd = m, .events = POLLIN, .revents = 0};
        if (poll(&mpfd, 1, 3000) != 1 || !(mpfd.revents & POLLIN)) {
            drain_ok = 0;
            break;
        }
        size_t want = filler_left < sizeof(tmp) ? filler_left : sizeof(tmp);
        ssize_t r = read(m, tmp, want);
        if (r <= 0) {
            drain_ok = 0;
            break;
        }
        filler_left -= (size_t)r;
    }

    char echoed[128];
    size_t echo_got = 0;
    while (drain_ok && echo_got < marker_len) {
        struct pollfd mpfd = {.fd = m, .events = POLLIN, .revents = 0};
        if (poll(&mpfd, 1, 3000) != 1 || !(mpfd.revents & POLLIN)) {
            break;
        }
        ssize_t r = read(m, echoed + echo_got, sizeof(echoed) - 1 - echo_got);
        if (r <= 0) break;
        echo_got += (size_t)r;
    }
    echoed[echo_got] = '\0';

    /* Ensure no duplicate echo bytes arrive afterward. */
    struct pollfd extra_pfd = {.fd = m, .events = POLLIN, .revents = 0};
    int extra_poll = poll(&extra_pfd, 1, 50);

    int ok = (filled > 0 && sent == (ssize_t)marker_len && slave_has_in &&
              drain_ok && echo_got == marker_len &&
              memcmp(echoed, marker, marker_len) == 0 &&
              extra_poll == 0);
    char msg[240];
    snprintf(msg, sizeof(msg),
             "filled=%zu sent=%zd slave_in=%d drain_ok=%d echo_got=%zu/%zu extra=%d",
             filled, sent, slave_has_in, drain_ok, echo_got, marker_len, extra_poll);
    check(ok, "case14_echo_backpressure_wakes_on_master_drain", msg);

    close(s);
    close(m);
}

/* Fill both master's upper Passive line-discipline buffer and the underlying
 * slave->master PTY ring with patterned bytes until both levels are full and
 * slave writes hit steady EAGAIN. */
static size_t fill_both_levels_pattern(int m, int s_nb, unsigned char *buf, size_t max_len) {
    size_t filled = 0;
    struct pollfd mpfd = {.fd = m, .events = POLLIN, .revents = 0};
    struct pollfd spfd = {.fd = s_nb, .events = POLLOUT, .revents = 0};

    while (filled < max_len) {
        size_t chunk = max_len - filled;
        if (chunk > 512) chunk = 512;
        ssize_t w = write(s_nb, buf + filled, chunk);
        if (w > 0) {
            filled += (size_t)w;
            continue;
        }
        if (w < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            while (filled < max_len) {
                ssize_t b = write(s_nb, buf + filled, 1);
                if (b > 0) {
                    filled += (size_t)b;
                } else {
                    break;
                }
            }
            /* Let master's Passive line discipline pull from the lower ring
             * into its upper read buffer via poll(). */
            mpfd.revents = 0;
            (void)poll(&mpfd, 1, 0);
            spfd.revents = 0;
            if (poll(&spfd, 1, 20) > 0 && (spfd.revents & POLLOUT)) {
                continue;
            }
            break;
        }
        break;
    }
    return filled;
}

/* Case 15: When both master's Passive upper buffer and the lower slave->master
 * PTY ring are full, a single short raw master read (with no subsequent read
 * or poll) must immediately refill from the lower ring and wake a blocked
 * 1-byte slave writer, preserving exact byte order and total count. */
static void test_passive_master_short_read_refills_and_wakes_writer(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case15_passive_master_short_read_refills_and_wakes_writer",
              "open_raw_pty failed");
        return;
    }

    const char *sname = ptsname(m);
    int s_nb = sname ? open(sname, O_RDWR | O_NOCTTY | O_NONBLOCK) : -1;
    if (s_nb < 0) {
        close(s);
        close(m);
        check(0, "case15_passive_master_short_read_refills_and_wakes_writer",
              "open O_NONBLOCK slave failed");
        return;
    }

    const size_t cap = 131072;
    unsigned char *expected = malloc(cap);
    unsigned char *drained = calloc(1, cap);
    if (!expected || !drained) {
        free(expected);
        free(drained);
        close(s_nb);
        close(s);
        close(m);
        check(0, "case15_passive_master_short_read_refills_and_wakes_writer", "malloc failed");
        return;
    }
    for (size_t i = 0; i < cap; i++) expected[i] = pattern_byte(i + 29);

    size_t filled = fill_both_levels_pattern(m, s_nb, expected, cap - 1);
    /* Verify steady EAGAIN before spawning the blocked 1-byte writer. */
    errno = 0;
    ssize_t probe_w = write(s_nb, "x", 1);
    int probe_eagain = (probe_w == -1 && (errno == EAGAIN || errno == EWOULDBLOCK));

    unsigned char tail_byte = expected[filled];
    pid_t writer = fork();
    if (writer < 0) {
        free(expected);
        free(drained);
        close(s_nb);
        close(s);
        close(m);
        check(0, "case15_passive_master_short_read_refills_and_wakes_writer", "fork failed");
        return;
    }
    if (writer == 0) {
        close(m);
        close(s_nb);
        ssize_t w = write(s, &tail_byte, 1);
        _exit(w == 1 ? 0 : 2);
    }

    int writer_slept = (wait_child_sleeping(writer, 3000) == 0);

    /* Master performs ONLY ONE short raw read and does NOT read or poll again
     * while waiting for the blocked 1-byte slave writer to complete. */
    const size_t short_len = 16;
    ssize_t first_read = read(m, drained, short_len);

    int st = 0;
    int writer_done = 0;
    for (int elapsed = 0; elapsed < 2000; elapsed++) {
        pid_t r = waitpid(writer, &st, WNOHANG);
        if (r == writer) {
            writer_done = 1;
            break;
        }
        sleep_ms(1);
    }
    if (!writer_done) {
        kill(writer, SIGKILL);
        waitpid(writer, &st, 0);
    }

    /* Drain remaining bytes and verify exact FIFO byte order and total count. */
    size_t expected_total = filled + (writer_done ? 1 : 0);
    size_t got = (first_read > 0) ? (size_t)first_read : 0;
    int drain_ok = (first_read == (ssize_t)short_len);
    while (drain_ok && got < expected_total) {
        struct pollfd mpfd = {.fd = m, .events = POLLIN, .revents = 0};
        if (poll(&mpfd, 1, 3000) != 1 || !(mpfd.revents & POLLIN)) {
            drain_ok = 0;
            break;
        }
        ssize_t r = read(m, drained + got, expected_total - got);
        if (r <= 0) {
            drain_ok = 0;
            break;
        }
        got += (size_t)r;
    }
    struct pollfd extra_pfd = {.fd = m, .events = POLLIN, .revents = 0};
    int extra_poll = poll(&extra_pfd, 1, 50);

    int data_ok = (drain_ok && got == filled + 1 &&
                   memcmp(drained, expected, filled + 1) == 0 && extra_poll == 0);
    int writer_ok = (writer_done && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    int ok = (filled > 0 && probe_eagain && writer_slept &&
              first_read == (ssize_t)short_len && writer_ok && data_ok);
    char msg[260];
    snprintf(msg, sizeof(msg),
             "filled=%zu eagain=%d slept=%d first=%zd done=%d st=0x%x got=%zu/%zu extra=%d data=%d",
             filled, probe_eagain, writer_slept, first_read, writer_done, st,
             got, filled + 1, extra_poll, data_ok);
    check(ok, "case15_passive_master_short_read_refills_and_wakes_writer", msg);

    free(expected);
    free(drained);
    close(s_nb);
    close(s);
    close(m);
}

/* Case 16: In TIOCPKT mode with both buffers full, a 1-byte header-only read
 * must not consume payload or trigger a spurious refill, while a data-frame
 * read must return a single TIOCPKT_DATA header (never duplicated across the
 * post-pop refill) and preserve all payload bytes in exact FIFO order. */
static void test_tiocpkt_single_header_across_passive_refill(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case16_tiocpkt_single_header_across_passive_refill", "open_raw_pty failed");
        return;
    }

    int pkt_on = 1;
    if (ioctl(m, TIOCPKT, &pkt_on) != 0) {
        close(s);
        close(m);
        check(0, "case16_tiocpkt_single_header_across_passive_refill", "ioctl(TIOCPKT) failed");
        return;
    }

    const char *sname = ptsname(m);
    int s_nb = sname ? open(sname, O_RDWR | O_NOCTTY | O_NONBLOCK) : -1;
    if (s_nb < 0) {
        close(s);
        close(m);
        check(0, "case16_tiocpkt_single_header_across_passive_refill",
              "open O_NONBLOCK slave failed");
        return;
    }

    const size_t cap = 131072;
    unsigned char *expected = malloc(cap);
    unsigned char *drained = calloc(1, cap);
    if (!expected || !drained) {
        free(expected);
        free(drained);
        close(s_nb);
        close(s);
        close(m);
        check(0, "case16_tiocpkt_single_header_across_passive_refill", "malloc failed");
        return;
    }
    for (size_t i = 0; i < cap; i++) expected[i] = pattern_byte(i + 47);

    size_t filled = fill_both_levels_pattern(m, s_nb, expected, cap);

    /* 1-byte header-only read: returns TIOCPKT_DATA without consuming payload
     * or spuriously making the full lower ring writable. */
    unsigned char hdr_only = 0xff;
    ssize_t r_hdr = read(m, &hdr_only, 1);
    struct pollfd spfd = {.fd = s_nb, .events = POLLOUT, .revents = 0};
    int poll_after_hdr = poll(&spfd, 1, 20);
    errno = 0;
    ssize_t w_after_hdr = write(s_nb, "x", 1);
    int no_spurious_refill = (poll_after_hdr == 0 && w_after_hdr == -1 &&
                              (errno == EAGAIN || errno == EWOULDBLOCK));

    /* Short data-frame read (1 header + 16 payload): must have a single
     * TIOCPKT_DATA header, exact first 16 payload bytes, and immediately make
     * the lower ring writable via post-pop refill. */
    unsigned char frame[513];
    ssize_t r_short = read(m, frame, 17);
    int short_ok = (r_short == 17 && frame[0] == TIOCPKT_DATA &&
                    memcmp(frame + 1, expected, 16) == 0);
    spfd.revents = 0;
    int poll_after_data = poll(&spfd, 1, 500);
    int refilled_after_data = (poll_after_data == 1 && (spfd.revents & POLLOUT) != 0);

    size_t got = 0;
    if (short_ok) {
        memcpy(drained, frame + 1, 16);
        got = 16;
    }

    int frames_ok = short_ok;
    while (frames_ok && got < filled) {
        struct pollfd mpfd = {.fd = m, .events = POLLIN, .revents = 0};
        if (poll(&mpfd, 1, 3000) != 1 || !(mpfd.revents & POLLIN)) {
            frames_ok = 0;
            break;
        }
        size_t want_payload = filled - got;
        if (want_payload > sizeof(frame) - 1) want_payload = sizeof(frame) - 1;
        ssize_t r = read(m, frame, want_payload + 1);
        if (r < 2 || frame[0] != TIOCPKT_DATA) {
            frames_ok = 0;
            break;
        }
        size_t payload_n = (size_t)(r - 1);
        if (got + payload_n > filled) {
            frames_ok = 0;
            break;
        }
        memcpy(drained + got, frame + 1, payload_n);
        got += payload_n;
    }

    struct pollfd extra_pfd = {.fd = m, .events = POLLIN, .revents = 0};
    int extra_poll = poll(&extra_pfd, 1, 50);
    int data_ok = (frames_ok && got == filled && memcmp(drained, expected, filled) == 0 &&
                   extra_poll == 0);
    int ok = (filled > 0 && r_hdr == 1 && hdr_only == TIOCPKT_DATA &&
              no_spurious_refill && short_ok && refilled_after_data && data_ok);
    char msg[260];
    snprintf(msg, sizeof(msg),
             "filled=%zu hdr=(%zd,0x%x) no_spur=%d short=%zd refilled=%d got=%zu/%zu extra=%d data=%d",
             filled, r_hdr, hdr_only, no_spurious_refill, r_short, refilled_after_data,
             got, filled, extra_poll, data_ok);
    check(ok, "case16_tiocpkt_single_header_across_passive_refill", msg);

    free(expected);
    free(drained);
    close(s_nb);
    close(s);
    close(m);
}

/* Case 17: Deterministic verification that a writer holding `Tty::write_lock`
 * (blocked on `OPOST|ONLCR` `'\n'` with room == 1, while external `poll(POLLOUT)`
 * is suppressed) still makes progress and finishes after a single 1-byte master
 * read releases one more byte (`1 -> 2`), without any second read or poll. */
static void test_lock_holder_progresses_on_single_space_release_while_pollout_suppressed(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) != 0) {
        check(0, "case17_lock_holder_progresses_while_pollout_suppressed", "open_raw_pty failed");
        return;
    }

    struct termios tio;
    if (tcgetattr(s, &tio) != 0) {
        close(s);
        close(m);
        check(0, "case17_lock_holder_progresses_while_pollout_suppressed", "tcgetattr failed");
        return;
    }
    tio.c_oflag |= (OPOST | ONLCR);
    if (tcsetattr(s, TCSANOW, &tio) != 0) {
        close(s);
        close(m);
        check(0, "case17_lock_holder_progresses_while_pollout_suppressed", "tcsetattr failed");
        return;
    }

    const char *sname = ptsname(m);
    int s_nb = sname ? open(sname, O_RDWR | O_NOCTTY | O_NONBLOCK) : -1;
    if (s_nb < 0) {
        close(s);
        close(m);
        check(0, "case17_lock_holder_progresses_while_pollout_suppressed",
              "open O_NONBLOCK slave failed");
        return;
    }

    const size_t cap = 131072;
    unsigned char *expected = malloc(cap);
    unsigned char *drained = calloc(1, cap + 16);
    if (!expected || !drained) {
        free(expected);
        free(drained);
        close(s_nb);
        close(s);
        close(m);
        check(0, "case17_lock_holder_progresses_while_pollout_suppressed", "malloc failed");
        return;
    }
    /* Fill using non-newline bytes so input:output is 1:1 during prefill. */
    for (size_t i = 0; i < cap; i++) {
        expected[i] = (unsigned char)('a' + (i % 26));
    }

    size_t filled = fill_both_levels_pattern(m, s_nb, expected, cap - 4);
    /* Drain exactly 1 byte on master so the lower PTY ring has room == 1:
     * enough for an ordinary byte, NOT enough for OPOST|ONLCR "\r\n". */
    ssize_t first_read = read(m, drained, 1);

    fflush(stdout);
    pid_t holder = fork();
    if (holder < 0) {
        free(expected);
        free(drained);
        close(s_nb);
        close(s);
        close(m);
        check(0, "case17_lock_holder_progresses_while_pollout_suppressed", "fork failed");
        return;
    }
    if (holder == 0) {
        close(m);
        close(s_nb);
        const char nl = '\n';
        ssize_t w = write(s, &nl, 1);
        close(s);
        _exit(w == 1 ? 0 : 2);
    }

    int holder_slept = (wait_child_sleeping(holder, 3000) == 0);

    /* External POLLOUT must be suppressed while holder owns write_lock,
     * and non-blocking write must fail with EAGAIN. */
    struct pollfd pfd = {.fd = s_nb, .events = POLLOUT, .revents = 0};
    int poll_locked = poll(&pfd, 1, 0);
    errno = 0;
    ssize_t nb_w = write(s_nb, "z", 1);
    int nb_err = errno;
    int still_blocked = (waitpid(holder, NULL, WNOHANG) == 0);

    /* Release EXACTLY ONE more byte (room 1 -> 2) with NO subsequent read/poll
     * until holder wakes and completes its 1-byte '\n' write. */
    ssize_t second_read = read(m, drained + 1, 1);

    int st = 0;
    int holder_done = 0;
    for (int elapsed = 0; elapsed < 2000; elapsed++) {
        if (waitpid(holder, &st, WNOHANG) == holder) {
            holder_done = 1;
            break;
        }
        sleep_ms(1);
    }
    if (!holder_done) {
        kill(holder, SIGKILL);
        waitpid(holder, &st, 0);
    }

    /* Drain the rest and verify exact filler + "\r\n" tail. */
    size_t expected_total = filled + 2;
    size_t got = (first_read == 1 ? 1 : 0) + (second_read == 1 ? 1 : 0);
    int drain_ok = (first_read == 1 && second_read == 1);
    while (drain_ok && got < expected_total) {
        struct pollfd mpfd = {.fd = m, .events = POLLIN, .revents = 0};
        if (poll(&mpfd, 1, 3000) != 1 || !(mpfd.revents & POLLIN)) {
            drain_ok = 0;
            break;
        }
        ssize_t r = read(m, drained + got, expected_total - got);
        if (r <= 0) {
            drain_ok = 0;
            break;
        }
        got += (size_t)r;
    }

    pfd.revents = 0;
    int poll_unlocked = poll(&pfd, 1, 500);
    int poll_unlocked_ok = (poll_unlocked == 1 && (pfd.revents & POLLOUT) != 0);
    int data_ok = (drain_ok && got == expected_total &&
                   memcmp(drained, expected, filled) == 0 &&
                   drained[filled] == '\r' && drained[filled + 1] == '\n');
    int holder_ok = (holder_done && WIFEXITED(st) && WEXITSTATUS(st) == 0);

    int ok = (filled > 0 && first_read == 1 && holder_slept &&
              poll_locked == 0 && nb_w == -1 && (nb_err == EAGAIN || nb_err == EWOULDBLOCK) &&
              still_blocked && second_read == 1 && holder_ok && data_ok && poll_unlocked_ok);
    char msg[280];
    snprintf(msg, sizeof(msg),
             "filled=%zu slept=%d poll_locked=%d nb=(%zd,%d) blocked=%d done=%d st=0x%x got=%zu/%zu data=%d unlocked=%d",
             filled, holder_slept, poll_locked, nb_w, nb_err, still_blocked,
             holder_done, st, got, expected_total, data_ok, poll_unlocked_ok);
    check(ok, "case17_lock_holder_progresses_while_pollout_suppressed", msg);

    free(expected);
    free(drained);
    close(s_nb);
    close(s);
    close(m);
}

/* Case 18: Linux UNIX98 PTY slave close & reopen semantics on master writes.
 * Matches Linux drivers/tty/pty.c (pty_common_install keeps slave->count >= 1
 * while master is open; pty_close sets TTY_OTHER_CLOSED on master and wakes
 * master read_wait & write_wait without vhangup):
 * 1) After last slave closes while buffer has room, poll(master, POLLOUT)
 *    reports POLLOUT|POLLHUP and non-blocking write(master) succeeds (not EIO);
 *    reopening the slave clears POLLHUP and delivers the buffered bytes.
 * 2) When a blocking master writer fills master->slave and sleeps, closing the
 *    last slave wakes poll(master, POLLOUT) with POLLHUP (without POLLOUT),
 *    leaves the blocked master write alive (no spurious EIO), and reopening the
 *    slave drains all bytes so the blocked master write completes cleanly. */
static void test_slave_close_and_reopen_preserves_master_write_and_pollhup(void) {
    int m = -1, s = -1;
    if (open_raw_pty(&m, &s) < 0) {
        check(0, "case18_slave_close_and_reopen_preserves_master_write_and_pollhup",
              "open_raw_pty failed");
        return;
    }
    const char *sname_ptr = ptsname(m);
    if (!sname_ptr) {
        close(s);
        close(m);
        check(0, "case18_slave_close_and_reopen_preserves_master_write_and_pollhup",
              "ptsname failed");
        return;
    }
    char sname[128];
    snprintf(sname, sizeof(sname), "%s", sname_ptr);

    /* Part 1: close slave while master->slave has room. */
    close(s);
    s = -1;

    int fl = fcntl(m, F_GETFL, 0);
    fcntl(m, F_SETFL, fl | O_NONBLOCK);
    struct pollfd pfd = {.fd = m, .events = POLLOUT, .revents = 0};
    int poll_closed_rc = poll(&pfd, 1, 0);
    int poll_closed_rev = pfd.revents;

    errno = 0;
    ssize_t w_after_close = write(m, "HI", 2);
    int w_after_close_err = errno;

    /* Reopen slave: POLLHUP clears and slave reads the buffered "HI". */
    int s2 = open(sname, O_RDWR | O_NOCTTY);
    int poll_reopen_rc = -1;
    int poll_reopen_rev = 0;
    char hi_buf[8] = {0};
    ssize_t hi_read = -1;
    if (s2 >= 0) {
        struct termios t;
        if (tcgetattr(s2, &t) == 0) {
            cfmakeraw(&t);
            tcsetattr(s2, TCSANOW, &t);
        }
        pfd.revents = 0;
        poll_reopen_rc = poll(&pfd, 1, 0);
        poll_reopen_rev = pfd.revents;
        struct pollfd spfd = {.fd = s2, .events = POLLIN, .revents = 0};
        if (poll(&spfd, 1, 2000) == 1 && (spfd.revents & POLLIN)) {
            hi_read = read(s2, hi_buf, 2);
        }
    }

    /* Part 2: blocking master writer fills buffer while s2 stays silent, then
     * s2 closes (waking POLLHUP on master without EIO), then s3 reopens & drains. */
    fcntl(m, F_SETFL, fl & ~O_NONBLOCK);
    const size_t total = 32768;
    unsigned char *payload = malloc(total);
    if (!payload || s2 < 0) {
        free(payload);
        if (s2 >= 0) close(s2);
        close(m);
        check(0, "case18_slave_close_and_reopen_preserves_master_write_and_pollhup",
              "setup failed");
        return;
    }
    memset(payload, 'Z', total);

    fflush(stdout);
    pid_t child = fork();
    if (child < 0) {
        free(payload);
        close(s2);
        close(m);
        check(0, "case18_slave_close_and_reopen_preserves_master_write_and_pollhup",
              "fork failed");
        return;
    }
    if (child == 0) {
        close(s2);
        size_t off = 0;
        while (off < total) {
            ssize_t n = write(m, payload + off, total - off);
            if (n <= 0) {
                free(payload);
                close(m);
                _exit(2);
            }
            off += (size_t)n;
        }
        free(payload);
        close(m);
        _exit(0);
    }
    free(payload);

    int child_slept = (wait_child_sleeping(child, 3000) == 0);
    pfd.revents = 0;
    int poll_full_before_close = poll(&pfd, 1, 0);

    /* Close last slave fd while master write is blocked on full buffer. */
    close(s2);
    s2 = -1;

    pfd.revents = 0;
    int poll_full_after_close = poll(&pfd, 1, 2000);
    int poll_full_after_rev = pfd.revents;
    int child_still_alive = (waitpid(child, NULL, WNOHANG) == 0);

    /* Reopen slave and drain all 32 KiB: blocked master writer must complete. */
    int s3 = open(sname, O_RDWR | O_NOCTTY | O_NONBLOCK);
    size_t drained = 0;
    int bytes_ok = 1;
    int child_done = 0;
    int st = 0;
    if (s3 >= 0) {
        struct termios t;
        if (tcgetattr(s3, &t) == 0) {
            cfmakeraw(&t);
            tcsetattr(s3, TCSANOW, &t);
        }
        unsigned char sink[1024];
        for (int i = 0; i < 600; i++) {
            for (;;) {
                ssize_t r = read(s3, sink, sizeof(sink));
                if (r <= 0) break;
                for (ssize_t k = 0; k < r; k++) {
                    if (sink[k] != 'Z') bytes_ok = 0;
                }
                drained += (size_t)r;
            }
            if (!child_done && waitpid(child, &st, WNOHANG) == child) {
                child_done = 1;
            }
            if (child_done && drained >= total) {
                break;
            }
            sleep_ms(5);
        }
        for (;;) {
            ssize_t r = read(s3, sink, sizeof(sink));
            if (r <= 0) break;
            for (ssize_t k = 0; k < r; k++) {
                if (sink[k] != 'Z') bytes_ok = 0;
            }
            drained += (size_t)r;
        }
        close(s3);
    }
    if (!child_done) {
        kill(child, SIGKILL);
        waitpid(child, &st, 0);
    }

    int part1_ok = (poll_closed_rc == 1 &&
                    (poll_closed_rev & (POLLOUT | POLLHUP)) == (POLLOUT | POLLHUP) &&
                    w_after_close == 2 &&
                    poll_reopen_rc == 1 &&
                    (poll_reopen_rev & POLLOUT) != 0 &&
                    (poll_reopen_rev & POLLHUP) == 0 &&
                    hi_read == 2 && memcmp(hi_buf, "HI", 2) == 0);
    int part2_ok = (child_slept &&
                    poll_full_before_close == 0 &&
                    poll_full_after_close == 1 &&
                    (poll_full_after_rev & POLLHUP) != 0 &&
                    (poll_full_after_rev & POLLOUT) == 0 &&
                    child_still_alive &&
                    child_done && WIFEXITED(st) && WEXITSTATUS(st) == 0 &&
                    drained == total && bytes_ok);
    char msg[320];
    snprintf(msg, sizeof(msg),
             "p1=(poll:%d/0x%x w:%zd/%d reopen:%d/0x%x hi:%zd) p2=(slept:%d pre:%d post:%d/0x%x alive:%d done:%d/0x%x drained:%zu/%zu ok:%d)",
             poll_closed_rc, poll_closed_rev, w_after_close, w_after_close_err,
             poll_reopen_rc, poll_reopen_rev, hi_read,
             child_slept, poll_full_before_close, poll_full_after_close, poll_full_after_rev,
             child_still_alive, child_done, st, drained, total, bytes_ok);
    check(part1_ok && part2_ok,
          "case18_slave_close_and_reopen_preserves_master_write_and_pollhup", msg);

    close(m);
}

int main(void) {

    test_slave_blocking_large_write();
    test_master_blocking_large_write();
    test_nonblock_eagain_and_pollout();
    test_opost_onlcr_across_boundary();
    test_slave_write_eio_after_master_close();
    test_multi_blocked_writers_wake_on_master_close();
    test_termios_onlcr_toggle_tx_readiness();
    test_partial_write_eintr_preserves_progress();
    test_concurrent_large_writes_serialized();
    test_tcoflush_wakes_blocked_writer();
    test_master_close_reports_pollhup();
    test_write_lock_signal_cancel_next_waiter_proceeds();
    test_pollout_suppressed_while_write_locked();
    test_echo_backpressure_wakes_on_master_drain();
    test_passive_master_short_read_refills_and_wakes_writer();
    test_tiocpkt_single_header_across_passive_refill();
    test_lock_holder_progresses_on_single_space_release_while_pollout_suppressed();
    test_slave_close_and_reopen_preserves_master_write_and_pollhup();

    if (failures != 0) {
        fprintf(stderr, "FAILED: %d check(s) failed\n", failures);
        return 1;
    }
    printf("ALL PASSED\n");
    return 0;
}
