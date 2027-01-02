#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

struct pty_pair {
    int master;
    int slave;
};

static int failures;

static void fail(const char *message)
{
    fprintf(stderr, "FAIL: %s (errno=%d: %s)\n", message, errno,
            strerror(errno));
    failures++;
}

static void sleep_us(long usec)
{
    struct timespec ts = {
        .tv_sec = usec / 1000000L,
        .tv_nsec = (usec % 1000000L) * 1000L,
    };
    while (nanosleep(&ts, &ts) < 0 && errno == EINTR) {
    }
}

static int set_nonblocking(int fd, int enabled)
{
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0)
        return -1;
    if (enabled)
        flags |= O_NONBLOCK;
    else
        flags &= ~O_NONBLOCK;
    return fcntl(fd, F_SETFL, flags);
}

static int open_pty(struct pty_pair *pty)
{
    pty->master = posix_openpt(O_RDWR | O_NOCTTY);
    if (pty->master < 0 || grantpt(pty->master) != 0
        || unlockpt(pty->master) != 0)
        return -1;

    char *name = ptsname(pty->master);
    if (name == NULL)
        return -1;

    pty->slave = open(name, O_RDWR | O_NOCTTY);
    if (pty->slave < 0)
        return -1;

    if (set_nonblocking(pty->master, 1) != 0
        || set_nonblocking(pty->slave, 1) != 0)
        return -1;

    return 0;
}

static void close_pty(struct pty_pair *pty)
{
    if (pty->master >= 0)
        close(pty->master);
    if (pty->slave >= 0)
        close(pty->slave);
    pty->master = -1;
    pty->slave = -1;
}

static int set_mode_action(int fd, int action, int canonical, int echo,
                           unsigned char vmin)
{
    struct termios term;
    if (tcgetattr(fd, &term) != 0)
        return -1;

    term.c_iflag &= (tcflag_t)~(ICRNL | IGNCR | INLCR | IXON);
    term.c_oflag &= (tcflag_t)~OPOST;
    term.c_lflag &= (tcflag_t)~(ISIG | IEXTEN);

    if (canonical)
        term.c_lflag |= ICANON;
    else
        term.c_lflag &= (tcflag_t)~ICANON;

    if (echo)
        term.c_lflag |= ECHO;
    else
        term.c_lflag &= (tcflag_t)~ECHO;

    term.c_cc[VMIN] = vmin;
    term.c_cc[VTIME] = 0;
    return tcsetattr(fd, action, &term);
}

static int set_mode(int fd, int canonical, int echo, unsigned char vmin)
{
    return set_mode_action(fd, TCSANOW, canonical, echo, vmin);
}

static int wait_readable(int fd, int timeout_ms)
{
    struct pollfd pfd = {.fd = fd, .events = POLLIN, .revents = 0};
    int rc;
    do {
        rc = poll(&pfd, 1, timeout_ms);
    } while (rc < 0 && errno == EINTR);
    return rc > 0 && (pfd.revents & POLLIN) != 0;
}

static void drain_nonblocking(int fd)
{
    unsigned char sink[256];
    for (;;) {
        ssize_t n = read(fd, sink, sizeof(sink));
        if (n > 0)
            continue;
        if (n < 0 && errno == EINTR)
            continue;
        break;
    }
}

static int write_all(int fd, const void *data, size_t len)
{
    const unsigned char *bytes = data;
    size_t offset = 0;
    while (offset < len) {
        drain_nonblocking(fd);
        ssize_t count = write(fd, bytes + offset, len - offset);
        if (count > 0) {
            offset += (size_t)count;
            continue;
        }
        if (count < 0 && errno == EINTR)
            continue;
        if (count < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            struct pollfd pfd = {
                .fd = fd, .events = POLLOUT | POLLIN, .revents = 0
            };
            int prc;
            do {
                prc = poll(&pfd, 1, 2000);
            } while (prc < 0 && errno == EINTR);
            if (prc > 0)
                continue;
        }
        return -1;
    }
    return 0;
}

static int read_exact(int fd, char *out, size_t len, int timeout_ms)
{
    size_t offset = 0;
    while (offset < len) {
        if (!wait_readable(fd, timeout_ms))
            return -1;
        ssize_t count = read(fd, out + offset, len - offset);
        if (count > 0) {
            offset += (size_t)count;
            continue;
        }
        if (count < 0 && (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK))
            continue;
        return -1;
    }
    return 0;
}

/*
 * Subtest 1: Leaving ICANON must immediately flush a partial line buffered in
 * line_buf even when no further input arrives after tcsetattr().
 */
static void test_canon_to_noncanon_immediate_flush(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    const char *prefix = "echo \"SQLITE";
    size_t len = strlen(prefix);
    char actual[64] = {0};

    if (open_pty(&pty) != 0 || set_mode(pty.slave, 1, 0, 1) != 0) {
        fail("subtest1: setup pty");
        close_pty(&pty);
        return;
    }

    if (write_all(pty.master, prefix, len) != 0) {
        fail("subtest1: write prefix");
        close_pty(&pty);
        return;
    }
    sleep_us(20000);
    if (wait_readable(pty.slave, 0)) {
        fail("subtest1: partial canonical line became readable before EOL");
        close_pty(&pty);
        return;
    }

    if (set_mode(pty.slave, 0, 0, 1) != 0) {
        fail("subtest1: switch to non-canonical");
        close_pty(&pty);
        return;
    }

    if (read_exact(pty.slave, actual, len, 1000) != 0
        || memcmp(actual, prefix, len) != 0) {
        fprintf(stderr, "subtest1: expected \"%s\", got \"%.*s\"\n",
                prefix, (int)len, actual);
        fail("subtest1: partial line not flushed on ICANON->!ICANON");
    }

    close_pty(&pty);
}

/*
 * Subtest 2: Prefix buffered during ICANON must precede suffix sent after
 * switching to !ICANON, and returning to ICANON must not splice stale bytes
 * into a later line.
 */
static void test_prefix_suffix_order_and_no_stale_line_buf(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    const char *prefix =
        "out=\"$(sqlite3 /tmp/test.db \"PRAGMA journal_mode=WAL;CREATE TABL";
    const char *suffix = "E t(id INT);\")\"\n";
    const char *expected =
        "out=\"$(sqlite3 /tmp/test.db \"PRAGMA journal_mode=WAL;CREATE TABLE t(id INT);\")\"\n";
    const char *next_line = "next_command\n";
    char actual[160] = {0};

    if (open_pty(&pty) != 0 || set_mode(pty.slave, 1, 0, 1) != 0) {
        fail("subtest2: setup pty");
        close_pty(&pty);
        return;
    }

    if (write_all(pty.master, prefix, strlen(prefix)) != 0) {
        fail("subtest2: write prefix");
        close_pty(&pty);
        return;
    }
    sleep_us(20000);
    if (wait_readable(pty.slave, 0)) {
        fail("subtest2: prefix readable before newline in canonical mode");
        close_pty(&pty);
        return;
    }

    if (set_mode(pty.slave, 0, 0, 1) != 0
        || write_all(pty.master, suffix, strlen(suffix)) != 0) {
        fail("subtest2: switch to non-canonical and write suffix");
        close_pty(&pty);
        return;
    }

    size_t expected_len = strlen(expected);
    if (read_exact(pty.slave, actual, expected_len, 1000) != 0
        || memcmp(actual, expected, expected_len) != 0) {
        fprintf(stderr, "subtest2: line1 mismatch: got \"%.*s\"\n",
                (int)expected_len, actual);
        fail("subtest2: prefix swallowed or reordered across ICANON->!ICANON");
        close_pty(&pty);
        return;
    }

    memset(actual, 0, sizeof(actual));
    if (set_mode(pty.slave, 1, 0, 1) != 0
        || write_all(pty.master, next_line, strlen(next_line)) != 0) {
        fail("subtest2: return to canonical and write next line");
        close_pty(&pty);
        return;
    }

    size_t next_len = strlen(next_line);
    if (read_exact(pty.slave, actual, next_len, 1000) != 0
        || memcmp(actual, next_line, next_len) != 0) {
        fprintf(stderr, "subtest2: line2 mismatch: got \"%.*s\"\n",
                (int)next_len, actual);
        fail("subtest2: stale line_buf leaked into subsequent canonical line");
    }

    close_pty(&pty);
}

struct chunk_writer_args {
    int master;
    const char *payload;
    size_t len;
    int error;
};

static void *chunk_writer_thread(void *arg)
{
    struct chunk_writer_args *ctx = arg;
    size_t offset = 0;
    while (offset < ctx->len) {
        size_t chunk = ctx->len - offset;
        if (chunk > 64)
            chunk = 64;
        if (write_all(ctx->master, ctx->payload + offset, chunk) != 0) {
            ctx->error = errno ? errno : EIO;
            return NULL;
        }
        offset += chunk;
        sleep_us(1000);
    }
    drain_nonblocking(ctx->master);
    return NULL;
}

/*
 * Subtest 3: Emulate ostool (64B chunks) feeding BusyBox ash interactive line
 * editing (toggling ICANON+ECHO on every newline). Every byte of all 40 lines
 * (~3.6 KiB) must arrive intact and in exact order.
 */
static void test_chunked_multiline_shell_mode_toggle(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    enum { NUM_LINES = 40, PAYLOAD_CAP = 8192 };
    char *expected = calloc(1, PAYLOAD_CAP);
    char *actual = calloc(1, PAYLOAD_CAP);
    if (expected == NULL || actual == NULL) {
        fail("subtest3: alloc buffers");
        free(expected);
        free(actual);
        return;
    }

    size_t expected_len = 0;
    for (int i = 0; i < NUM_LINES; i++) {
        int written = snprintf(
            expected + expected_len, PAYLOAD_CAP - expected_len,
            "cmd_%02d=\"$(sqlite3 /tmp/t.db \"SELECT %d, 'payload_alpha_beta_gamma_delta';\")\"\n",
            i, i);
        if (written <= 0 || expected_len + (size_t)written >= PAYLOAD_CAP) {
            fail("subtest3: build payload");
            free(expected);
            free(actual);
            return;
        }
        expected_len += (size_t)written;
    }

    if (open_pty(&pty) != 0 || set_mode(pty.slave, 0, 0, 1) != 0) {
        fail("subtest3: setup pty");
        close_pty(&pty);
        free(expected);
        free(actual);
        return;
    }

    struct chunk_writer_args args = {
        .master = pty.master,
        .payload = expected,
        .len = expected_len,
        .error = 0,
    };
    pthread_t writer;
    if (pthread_create(&writer, NULL, chunk_writer_thread, &args) != 0) {
        fail("subtest3: spawn writer thread");
        close_pty(&pty);
        free(expected);
        free(actual);
        return;
    }

    size_t received = 0;
    int read_failed = 0;
    for (int line = 0; line < NUM_LINES; line++) {
        if (set_mode(pty.slave, 0, 0, 1) != 0) {
            fail("subtest3: enter non-canonical for line");
            read_failed = 1;
            break;
        }
        while (received < PAYLOAD_CAP) {
            char ch = 0;
            if (read_exact(pty.slave, &ch, 1, 3000) != 0) {
                fprintf(stderr, "subtest3: timeout at line %d, received %zu/%zu bytes\n",
                        line, received, expected_len);
                fail("subtest3: short read / hang while reading multi-line stream");
                read_failed = 1;
                break;
            }
            actual[received++] = ch;
            if (ch == '\n')
                break;
        }
        if (read_failed)
            break;

        /* Emulate shell restoring canonical+ECHO mode while running command. */
        if (set_mode(pty.slave, 1, 1, 1) != 0) {
            fail("subtest3: restore canonical mode");
            read_failed = 1;
            break;
        }
        sleep_us(1500);
    }

    pthread_join(writer, NULL);
    drain_nonblocking(pty.master);

    if (args.error != 0) {
        errno = args.error;
        fail("subtest3: writer thread failed");
    } else if (!read_failed) {
        if (received != expected_len || memcmp(actual, expected, expected_len) != 0) {
            size_t diff = 0;
            while (diff < received && diff < expected_len
                   && actual[diff] == expected[diff])
                diff++;
            fprintf(stderr,
                    "subtest3: stream corrupted at offset %zu (received=%zu expected=%zu)\n"
                    "  expected: \"%.48s\"\n  actual:   \"%.48s\"\n",
                    diff, received, expected_len, expected + diff, actual + diff);
            fail("subtest3: chunked multi-line stream corrupted across ICANON toggles");
        }
    }

    close_pty(&pty);
    free(expected);
    free(actual);
}

struct blocked_poll_reader {
    int slave;
    int ready_fd;
    size_t expected_len;
    char buf[64];
    int ok;
    int err;
};

static void *blocked_poll_reader_thread(void *arg)
{
    struct blocked_poll_reader *ctx = arg;
    char sig = 1;
    ssize_t wr;
    do {
        wr = write(ctx->ready_fd, &sig, 1);
    } while (wr < 0 && errno == EINTR);

    if (!wait_readable(ctx->slave, 2000)) {
        ctx->err = ETIMEDOUT;
        return NULL;
    }

    if (read_exact(ctx->slave, ctx->buf, ctx->expected_len, 1000) != 0) {
        ctx->err = errno ? errno : EIO;
        return NULL;
    }

    ctx->ok = 1;
    return NULL;
}

/*
 * Subtest 4: Lowering VMIN while a reader thread is ALREADY blocked in poll()
 * must actively wake input_ready (not merely pass on a post-tcsetattr poll()).
 */
static void test_vmin_lowering_wakes_blocked_poll(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    const char *data = "abc";
    int ready[2] = {-1, -1};

    if (open_pty(&pty) != 0 || set_mode(pty.slave, 0, 0, 8) != 0
        || pipe(ready) != 0) {
        fail("subtest4: setup pty/pipe");
        goto cleanup;
    }

    if (write_all(pty.master, data, 3) != 0) {
        fail("subtest4: write 3 bytes");
        goto cleanup;
    }
    sleep_us(20000);
    if (wait_readable(pty.slave, 0)) {
        fail("subtest4: readable before VMIN=8 satisfied");
        goto cleanup;
    }

    struct blocked_poll_reader rctx = {
        .slave = pty.slave,
        .ready_fd = ready[1],
        .expected_len = 3,
        .buf = {0},
        .ok = 0,
        .err = 0,
    };
    pthread_t tid;
    if (pthread_create(&tid, NULL, blocked_poll_reader_thread, &rctx) != 0) {
        fail("subtest4: spawn blocked reader");
        goto cleanup;
    }

    char sig = 0;
    ssize_t rd;
    do {
        rd = read(ready[0], &sig, 1);
    } while (rd < 0 && errno == EINTR);
    /* Give the reader thread time to park inside kernel poll(). */
    sleep_us(40000);

    if (set_mode(pty.slave, 0, 0, 1) != 0) {
        fail("subtest4: lower VMIN to 1");
        pthread_join(tid, NULL);
        goto cleanup;
    }

    pthread_join(tid, NULL);
    if (!rctx.ok || memcmp(rctx.buf, data, 3) != 0) {
        errno = rctx.err;
        fail("subtest4: lowering VMIN failed to wake already-blocked poll()");
    }

cleanup:
    if (ready[0] >= 0)
        close(ready[0]);
    if (ready[1] >= 0)
        close(ready[1]);
    close_pty(&pty);
}

/*
 * Subtest 5: Leaving ICANON via TCSADRAIN (TCSETSW) while a reader thread is
 * ALREADY blocked in poll() must flush line_buf and wake the blocked reader.
 */
static void test_canon_switch_tcsadrain_wakes_blocked_reader(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    const char *prefix = "blocked-prefix";
    size_t len = strlen(prefix);
    int ready[2] = {-1, -1};

    if (open_pty(&pty) != 0 || set_mode(pty.slave, 1, 0, 1) != 0
        || pipe(ready) != 0) {
        fail("subtest5: setup pty/pipe");
        goto cleanup;
    }

    if (write_all(pty.master, prefix, len) != 0) {
        fail("subtest5: write prefix");
        goto cleanup;
    }
    sleep_us(20000);
    if (wait_readable(pty.slave, 0)) {
        fail("subtest5: partial canonical line readable before EOL");
        goto cleanup;
    }

    struct blocked_poll_reader rctx = {
        .slave = pty.slave,
        .ready_fd = ready[1],
        .expected_len = len,
        .buf = {0},
        .ok = 0,
        .err = 0,
    };
    pthread_t tid;
    if (pthread_create(&tid, NULL, blocked_poll_reader_thread, &rctx) != 0) {
        fail("subtest5: spawn blocked reader");
        goto cleanup;
    }

    char sig = 0;
    ssize_t rd;
    do {
        rd = read(ready[0], &sig, 1);
    } while (rd < 0 && errno == EINTR);
    sleep_us(40000);

    if (set_mode_action(pty.slave, TCSADRAIN, 0, 0, 1) != 0) {
        fail("subtest5: tcsetattr TCSADRAIN !ICANON");
        pthread_join(tid, NULL);
        goto cleanup;
    }

    pthread_join(tid, NULL);
    if (!rctx.ok || memcmp(rctx.buf, prefix, len) != 0) {
        errno = rctx.err;
        fail("subtest5: TCSADRAIN ICANON->!ICANON failed to wake blocked reader");
    }

cleanup:
    if (ready[0] >= 0)
        close(ready[0]);
    if (ready[1] >= 0)
        close(ready[1]);
    close_pty(&pty);
}

/*
 * Subtest 6: Leaving ICANON via TCSAFLUSH (TCSETSF) must discard any buffered
 * line_buf rather than flushing it, and VMIN=0 returns 0 immediately on empty.
 */
static void test_tcsaflush_discards_line_buf_and_vmin_zero(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    const char *stale = "stale-prefix";
    const char *fresh = "fresh";
    char actual[32] = {0};

    if (open_pty(&pty) != 0 || set_mode(pty.slave, 1, 0, 1) != 0) {
        fail("subtest6: setup pty");
        close_pty(&pty);
        return;
    }

    if (write_all(pty.master, stale, strlen(stale)) != 0) {
        fail("subtest6: write stale prefix");
        close_pty(&pty);
        return;
    }
    sleep_us(20000);
    if (wait_readable(pty.slave, 0)) {
        fail("subtest6: stale prefix readable before EOL");
        close_pty(&pty);
        return;
    }

    /* TCSAFLUSH + !ICANON + VMIN=0 must discard stale line_buf */
    if (set_mode_action(pty.slave, TCSAFLUSH, 0, 0, 0) != 0) {
        fail("subtest6: tcsetattr TCSAFLUSH !ICANON VMIN=0");
        close_pty(&pty);
        return;
    }
    if (wait_readable(pty.slave, 0)) {
        fail("subtest6: stale prefix was flushed instead of discarded by TCSAFLUSH");
        close_pty(&pty);
        return;
    }

    /* Blocking read with VMIN=0, VTIME=0 on empty buffer returns 0 */
    if (set_nonblocking(pty.slave, 0) != 0) {
        fail("subtest6: set slave blocking");
        close_pty(&pty);
        return;
    }
    ssize_t z = read(pty.slave, actual, sizeof(actual));
    if (z != 0) {
        fprintf(stderr, "subtest6: VMIN=0 read returned %zd (expected 0)\n", z);
        fail("subtest6: VMIN=0 empty read did not return 0");
        close_pty(&pty);
        return;
    }
    if (set_nonblocking(pty.slave, 1) != 0) {
        fail("subtest6: restore slave nonblocking");
        close_pty(&pty);
        return;
    }

    if (write_all(pty.master, fresh, strlen(fresh)) != 0) {
        fail("subtest6: write fresh payload");
        close_pty(&pty);
        return;
    }
    if (read_exact(pty.slave, actual, strlen(fresh), 1000) != 0
        || memcmp(actual, fresh, strlen(fresh)) != 0) {
        fprintf(stderr, "subtest6: expected \"%s\", got \"%.*s\"\n",
                fresh, (int)strlen(fresh), actual);
        fail("subtest6: fresh payload corrupted after TCSAFLUSH");
    }

    close_pty(&pty);
}

/*
 * Subtest 7: INLCR translates NL -> CR in both non-canonical and canonical
 * modes, mutually exclusive with ICRNL/IGNCR (matching Linux n_tty).
 */
static void test_inlcr_input_translation(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    struct termios term;
    char actual[32] = {0};

    if (open_pty(&pty) != 0 || tcgetattr(pty.slave, &term) != 0) {
        fail("subtest7: setup pty");
        close_pty(&pty);
        return;
    }

    /* 7a. Non-canonical INLCR alone: "a\nb\rc" -> "a\rb\rc" */
    term.c_iflag = INLCR;
    term.c_oflag = 0;
    term.c_lflag = 0;
    term.c_cc[VMIN] = 1;
    term.c_cc[VTIME] = 0;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0
        || write_all(pty.master, "a\nb\rc", 5) != 0
        || read_exact(pty.slave, actual, 5, 1000) != 0
        || memcmp(actual, "a\rb\rc", 5) != 0) {
        fail("subtest7: non-canonical INLCR translation");
        close_pty(&pty);
        return;
    }

    /* 7b. Non-canonical INLCR | ICRNL swaps CR <-> NL without double-mapping */
    term.c_iflag = INLCR | ICRNL;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0
        || write_all(pty.master, "\r\n", 2) != 0
        || read_exact(pty.slave, actual, 2, 1000) != 0
        || memcmp(actual, "\n\r", 2) != 0) {
        fail("subtest7: non-canonical INLCR|ICRNL swap");
        close_pty(&pty);
        return;
    }

    /* 7c. Non-canonical INLCR | IGNCR drops CR and translates NL -> CR */
    term.c_iflag = INLCR | IGNCR;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0
        || write_all(pty.master, "\r\n", 2) != 0
        || read_exact(pty.slave, actual, 1, 1000) != 0
        || actual[0] != '\r') {
        fail("subtest7: non-canonical INLCR|IGNCR");
        close_pty(&pty);
        return;
    }

    /* 7d. Canonical INLCR | ICRNL: NL -> CR stays buffered; CR -> NL commits line */
    term.c_iflag = INLCR | ICRNL;
    term.c_lflag = ICANON;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0
        || write_all(pty.master, "a\nb", 3) != 0) {
        fail("subtest7: canonical INLCR|ICRNL write prefix");
        close_pty(&pty);
        return;
    }
    sleep_us(20000);
    if (wait_readable(pty.slave, 0)) {
        fail("subtest7: translated CR should not terminate canonical line");
        close_pty(&pty);
        return;
    }
    if (write_all(pty.master, "\r", 1) != 0
        || read_exact(pty.slave, actual, 4, 1000) != 0
        || memcmp(actual, "a\rb\n", 4) != 0) {
        fail("subtest7: canonical INLCR|ICRNL did not preserve CR and commit on translated NL");
    }

    close_pty(&pty);
}

/*
 * Subtest 8: Canonical VKILL clears the line buffer regardless of ECHOK;
 * ECHOK only appends a newline to the echoed VKILL character when ECHO is set.
 */
static void test_vkill_independent_of_echok(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    struct termios term;
    char actual[32] = {0};
    char echoed[32] = {0};

    if (open_pty(&pty) != 0 || tcgetattr(pty.slave, &term) != 0) {
        fail("subtest8: setup pty");
        close_pty(&pty);
        return;
    }

    /* 8a. VKILL clears line even when both ECHO and ECHOK are cleared */
    term.c_iflag = 0;
    term.c_oflag = 0;
    term.c_lflag = ICANON;
    term.c_cc[VKILL] = 0x15;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0
        || write_all(pty.master, "abc\x15xyz\n", 8) != 0
        || read_exact(pty.slave, actual, 4, 1000) != 0
        || memcmp(actual, "xyz\n", 4) != 0) {
        fail("subtest8: VKILL did not clear canonical line without ECHOK");
        close_pty(&pty);
        return;
    }

    /* 8b. ECHO | ECHOCTL without ECHOK echoes ^U without trailing newline */
    term.c_oflag = 0;
    term.c_lflag = ICANON | ECHO | ECHOCTL;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0) {
        fail("subtest8: tcsetattr ECHO !ECHOK");
        close_pty(&pty);
        return;
    }
    drain_nonblocking(pty.master);
    if (write(pty.master, "ab\x15z\n", 5) != 5
        || read_exact(pty.slave, actual, 2, 1000) != 0
        || memcmp(actual, "z\n", 2) != 0
        || read_exact(pty.master, echoed, 6, 1000) != 0
        || memcmp(echoed, "ab^Uz\n", 6) != 0) {
        fail("subtest8: ECHO !ECHOK slave output or echo mismatch");
        close_pty(&pty);
        return;
    }

    /* 8c. ECHO | ECHOK | ECHOCTL with OPOST|ONLCR appends CRLF after ^U */
    term.c_oflag = OPOST | ONLCR;
    term.c_lflag = ICANON | ECHO | ECHOK | ECHOCTL;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0) {
        fail("subtest8: tcsetattr ECHO|ECHOK");
        close_pty(&pty);
        return;
    }
    drain_nonblocking(pty.master);
    if (write(pty.master, "ab\x15z\n", 5) != 5
        || read_exact(pty.slave, actual, 2, 1000) != 0
        || memcmp(actual, "z\n", 2) != 0
        || read_exact(pty.master, echoed, 9, 1000) != 0
        || memcmp(echoed, "ab^U\r\nz\r\n", 9) != 0) {
        fail("subtest8: ECHO|ECHOK slave output or echo mismatch");
        close_pty(&pty);
        return;
    }

    /* 8d. Empty canonical line produces no echo for VKILL or VERASE */
    term.c_cc[VERASE] = 0x7f;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0) {
        fail("subtest8: tcsetattr empty-line echo check");
        close_pty(&pty);
        return;
    }
    drain_nonblocking(pty.master);
    if (write(pty.master, "\x15\x7fz\n", 4) != 4
        || read_exact(pty.slave, actual, 2, 1000) != 0
        || memcmp(actual, "z\n", 2) != 0
        || read_exact(pty.master, echoed, 3, 1000) != 0
        || memcmp(echoed, "z\r\n", 3) != 0) {
        fail("subtest8: empty-line VKILL/VERASE echoed unexpected bytes");
        close_pty(&pty);
        return;
    }
    drain_nonblocking(pty.master);
    if (write(pty.master, "ab\x15\x15z\n", 6) != 6
        || read_exact(pty.slave, actual, 2, 1000) != 0
        || memcmp(actual, "z\n", 2) != 0
        || read_exact(pty.master, echoed, 9, 1000) != 0
        || memcmp(echoed, "ab^U\r\nz\r\n", 9) != 0) {
        fail("subtest8: repeated VKILL on emptied line echoed unexpected bytes");
        close_pty(&pty);
        return;
    }

    /* 8e. Default ECHO|ECHOE|ECHOK|ECHOKE|ECHOCTL visually erases line without CRLF */
    term.c_oflag = OPOST | ONLCR;
    term.c_lflag = ICANON | ECHO | ECHOE | ECHOK | ECHOKE | ECHOCTL;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0) {
        fail("subtest8: tcsetattr default ECHOE|ECHOK|ECHOKE");
        close_pty(&pty);
        return;
    }
    drain_nonblocking(pty.master);
    if (write(pty.master, "ab\x15z\n", 5) != 5
        || read_exact(pty.slave, actual, 2, 1000) != 0
        || memcmp(actual, "z\n", 2) != 0
        || read_exact(pty.master, echoed, 11, 1000) != 0
        || memcmp(echoed, "ab\x08 \x08\x08 \x08z\r\n", 11) != 0) {
        fail("subtest8: ECHOE|ECHOK|ECHOKE visual erase mismatch");
    }

    close_pty(&pty);
}

/*
 * Subtest 9: Control characters set to _POSIX_VDISABLE (0) must not match
 * NUL bytes in canonical mode; NUL bytes stay buffered until real EOL.
 */
static void test_posix_vdisable_nul_bytes(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    struct termios term;
    char actual[16] = {0};

    if (open_pty(&pty) != 0 || tcgetattr(pty.slave, &term) != 0) {
        fail("subtest9: setup pty");
        close_pty(&pty);
        return;
    }

    term.c_iflag = 0;
    term.c_oflag = 0;
    term.c_lflag = ICANON | ISIG;
    term.c_cc[VEOL] = 0;
    term.c_cc[VEOL2] = 0;
    term.c_cc[VKILL] = 0;
    term.c_cc[VERASE] = 0;
    term.c_cc[VEOF] = 0;
    term.c_cc[VINTR] = 0;
    term.c_cc[VQUIT] = 0;
    term.c_cc[VSUSP] = 0;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0
        || write_all(pty.master, "a\0b", 3) != 0) {
        fail("subtest9: setup and write NUL prefix");
        close_pty(&pty);
        return;
    }

    sleep_us(20000);
    if (wait_readable(pty.slave, 0)) {
        fail("subtest9: NUL byte triggered disabled VEOL/VEOF prematurely");
        close_pty(&pty);
        return;
    }
    if (write_all(pty.master, "\n", 1) != 0
        || read_exact(pty.slave, actual, 4, 1000) != 0
        || memcmp(actual, "a\0b\n", 4) != 0) {
        fail("subtest9: canonical line did not preserve NUL byte");
        close_pty(&pty);
        return;
    }

    /*
     * 9b. Default IXON|IEXTEN special characters (VSTOP/VSTART/VWERASE) must be
     * consumed rather than leaked into canonical read(), while clearing IXON
     * and IEXTEN delivers those same bytes verbatim.
     */
    term.c_iflag = ICRNL | IXON;
    term.c_oflag = 0;
    term.c_lflag = ICANON | IEXTEN;
    term.c_cc[VSTART] = 0x11;
    term.c_cc[VSTOP] = 0x13;
    term.c_cc[VWERASE] = 0x17;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0
        || write_all(pty.master, "\x13\x11\x17""a\x13\x11""b\n", 8) != 0
        || read_exact(pty.slave, actual, 3, 1000) != 0
        || memcmp(actual, "ab\n", 3) != 0) {
        fail("subtest9: IXON/IEXTEN special chars leaked into canonical read");
        close_pty(&pty);
        return;
    }

    term.c_iflag = ICRNL;
    term.c_lflag = ICANON;
    if (tcsetattr(pty.slave, TCSANOW, &term) != 0
        || write_all(pty.master, "a\x13\x11\x17""b\n", 6) != 0
        || read_exact(pty.slave, actual, 6, 1000) != 0
        || memcmp(actual, "a\x13\x11\x17""b\n", 6) != 0) {
        fail("subtest9: disabling IXON/IEXTEN did not preserve control bytes");
    }

    close_pty(&pty);
}

int main(void)
{
    test_canon_to_noncanon_immediate_flush();
    test_prefix_suffix_order_and_no_stale_line_buf();
    test_chunked_multiline_shell_mode_toggle();
    test_vmin_lowering_wakes_blocked_poll();
    test_canon_switch_tcsadrain_wakes_blocked_reader();
    test_tcsaflush_discards_line_buf_and_vmin_zero();
    test_inlcr_input_translation();
    test_vkill_independent_of_echok();
    test_posix_vdisable_nul_bytes();

    if (failures != 0) {
        fprintf(stderr, "test-tty-canon-switch: %d failure(s)\n", failures);
        return 1;
    }
    puts("test-tty-canon-switch: PASS");
    return 0;
}
