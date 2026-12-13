#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#ifndef TIOCINQ
#define TIOCINQ FIONREAD
#endif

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

static void sleep_ms(long ms)
{
    struct timespec ts = {
        .tv_sec = ms / 1000L,
        .tv_nsec = (ms % 1000L) * 1000000L,
    };
    while (nanosleep(&ts, &ts) < 0 && errno == EINTR) {
    }
}

static int write_all(int fd, const void *buf, size_t len)
{
    const unsigned char *p = (const unsigned char *)buf;
    size_t written = 0;

    while (written < len) {
        ssize_t n = write(fd, p + written, len - written);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        written += (size_t)n;
    }
    return 0;
}

static int read_exact(int fd, void *buf, size_t len)
{
    unsigned char *p = (unsigned char *)buf;
    size_t got = 0;

    for (int attempt = 0; attempt < 200 && got < len; attempt++) {
        ssize_t n = read(fd, p + got, len - got);
        if (n > 0) {
            got += (size_t)n;
            continue;
        }
        if (n < 0 && (errno == EINTR || errno == EAGAIN)) {
            sleep_ms(1);
            continue;
        }
        return -1;
    }
    return got == len ? 0 : -1;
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

static int open_pty(struct pty_pair *pty, int canonical)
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

    struct termios term;
    if (tcgetattr(pty->slave, &term) != 0)
        return -1;
    if (canonical) {
        term.c_lflag |= ICANON;
        term.c_lflag &= ~(tcflag_t)(ECHO | ECHONL);
        term.c_iflag &= ~(tcflag_t)(ICRNL | INLCR | IGNCR);
        term.c_cc[VEOF] = 0x04;
    } else {
        cfmakeraw(&term);
        term.c_cc[VMIN] = 1;
        term.c_cc[VTIME] = 0;
    }
    if (tcsetattr(pty->slave, TCSANOW, &term) != 0
        || set_nonblocking(pty->master, 1) != 0
        || set_nonblocking(pty->slave, 1) != 0)
        return -1;
    return 0;
}

static void close_pty(struct pty_pair *pty)
{
    if (pty->master >= 0) {
        close(pty->master);
        pty->master = -1;
    }
    if (pty->slave >= 0) {
        close(pty->slave);
        pty->slave = -1;
    }
}

static int query_inq_both(int fd, int *out_fionread, int *out_tiocinq)
{
    int v1 = -1;
    int v2 = -1;

    if (ioctl(fd, FIONREAD, &v1) != 0)
        return -1;
    if (ioctl(fd, TIOCINQ, &v2) != 0)
        return -1;
    *out_fionread = v1;
    *out_tiocinq = v2;
    return 0;
}

static int expect_inq_eq(int fd, int expected, const char *label)
{
    int v1 = -1;
    int v2 = -1;

    for (int attempt = 0; attempt < 50; attempt++) {
        if (query_inq_both(fd, &v1, &v2) != 0) {
            fail(label);
            return -1;
        }
        if (v1 == expected && v2 == expected)
            return 0;
        if (expected == 0 && attempt == 0)
            break;
        sleep_ms(1);
    }

    fprintf(stderr,
            "FAIL: %s (expected=%d, got FIONREAD=%d TIOCINQ=%d)\n",
            label, expected, v1, v2);
    failures++;
    return -1;
}

static void expect_outq_eq(int fd, int expected, const char *label)
{
    int val = -1;

    if (ioctl(fd, TIOCOUTQ, &val) != 0) {
        fail(label);
        return;
    }
    if (val != expected) {
        fprintf(stderr, "FAIL: %s (expected TIOCOUTQ=%d, got=%d)\n", label,
                expected, val);
        failures++;
    }
}

static void check_raw_pty(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    char buf[16];

    if (open_pty(&pty, 0) != 0) {
        fail("open raw PTY");
        close_pty(&pty);
        return;
    }

    expect_inq_eq(pty.slave, 0, "raw slave initial FIONREAD == 0");
    expect_inq_eq(pty.master, 0, "raw master initial FIONREAD == 0");
    expect_outq_eq(pty.slave, 0, "raw slave initial TIOCOUTQ == 0");
    expect_outq_eq(pty.master, 0, "raw master initial TIOCOUTQ == 0");

    if (write_all(pty.master, "abcde", 5) != 0)
        fail("write 5 bytes to raw master");
    expect_inq_eq(pty.slave, 5, "raw slave FIONREAD == 5 after write");
    expect_outq_eq(pty.master, 0, "raw master TIOCOUTQ == 0 after write");

    if (read_exact(pty.slave, buf, 2) != 0 || memcmp(buf, "ab", 2) != 0)
        fail("partial read 2 bytes from raw slave");
    expect_inq_eq(pty.slave, 3, "raw slave FIONREAD == 3 after partial read");

    if (read_exact(pty.slave, buf, 3) != 0 || memcmp(buf, "cde", 3) != 0)
        fail("read remaining 3 bytes from raw slave");
    expect_inq_eq(pty.slave, 0, "raw slave FIONREAD == 0 after drain");

    if (write_all(pty.slave, "1234567", 7) != 0)
        fail("write 7 bytes to raw slave");
    expect_inq_eq(pty.master, 7, "raw master FIONREAD == 7 after write");
    expect_outq_eq(pty.slave, 0, "raw slave TIOCOUTQ == 0 after write");

    if (read_exact(pty.master, buf, 3) != 0 || memcmp(buf, "123", 3) != 0)
        fail("partial read 3 bytes from raw master");
    expect_inq_eq(pty.master, 4, "raw master FIONREAD == 4 after partial read");

    if (ioctl(pty.master, TCFLSH, TCIFLUSH) != 0)
        fail("master TCIFLUSH");
    expect_inq_eq(pty.master, 0, "raw master FIONREAD == 0 after TCIFLUSH");

    /* VMIN must not inflate/suppress FIONREAD in non-canonical mode. */
    struct termios term;
    if (tcgetattr(pty.slave, &term) != 0) {
        fail("tcgetattr for VMIN=10");
    } else {
        term.c_cc[VMIN] = 10;
        term.c_cc[VTIME] = 0;
        if (tcsetattr(pty.slave, TCSANOW, &term) != 0)
            fail("tcsetattr VMIN=10");
        if (write_all(pty.master, "wxyz", 4) != 0)
            fail("write 4 bytes under VMIN=10");
        expect_inq_eq(pty.slave, 4,
                      "non-canonical FIONREAD reports 4 even with VMIN=10");
        term.c_cc[VMIN] = 1;
        if (tcsetattr(pty.slave, TCSANOW, &term) != 0)
            fail("restore VMIN=1");
        if (read_exact(pty.slave, buf, 4) != 0 || memcmp(buf, "wxyz", 4) != 0)
            fail("drain VMIN bytes");
        expect_inq_eq(pty.slave, 0, "slave FIONREAD == 0 after VMIN drain");
    }

    close_pty(&pty);
}

static void check_canonical_pty(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};
    char buf[32];

    if (open_pty(&pty, 1) != 0) {
        fail("open canonical PTY");
        close_pty(&pty);
        return;
    }

    if (write_all(pty.master, "hello", 5) != 0)
        fail("write partial canonical line");
    sleep_ms(10);
    expect_inq_eq(pty.slave, 0,
                  "canonical FIONREAD hides incomplete line");

    if (write_all(pty.master, "\n", 1) != 0)
        fail("write newline");
    expect_inq_eq(pty.slave, 6,
                  "canonical FIONREAD reveals completed line");

    if (write_all(pty.master, "world", 5) != 0)
        fail("write trailing partial canonical line");
    sleep_ms(10);
    expect_inq_eq(pty.slave, 6,
                  "canonical FIONREAD excludes trailing incomplete line");

    if (read_exact(pty.slave, buf, 6) != 0 || memcmp(buf, "hello\n", 6) != 0)
        fail("read completed canonical line");
    expect_inq_eq(pty.slave, 0,
                  "canonical FIONREAD == 0 while only partial line remains");

    /* Leaving ICANON exposes buffered partial line immediately. */
    struct termios term;
    if (tcgetattr(pty.slave, &term) != 0) {
        fail("tcgetattr before ICANON off");
    } else {
        term.c_lflag &= ~(tcflag_t)ICANON;
        term.c_cc[VMIN] = 1;
        term.c_cc[VTIME] = 0;
        if (tcsetattr(pty.slave, TCSANOW, &term) != 0)
            fail("tcsetattr ICANON off");
        expect_inq_eq(pty.slave, 5,
                      "switching ICANON->raw exposes partial line in FIONREAD");
        if (read_exact(pty.slave, buf, 5) != 0
            || memcmp(buf, "world", 5) != 0)
            fail("read exposed partial line");
        expect_inq_eq(pty.slave, 0, "raw FIONREAD == 0 after exposed line read");

        term.c_lflag |= ICANON;
        if (tcsetattr(pty.slave, TCSANOW, &term) != 0)
            fail("tcsetattr ICANON on");
    }

    /* VEOF after non-empty partial line commits payload without the VEOF byte. */
    if (write_all(pty.master, "abc\x04", 4) != 0)
        fail("write abc + VEOF");
    expect_inq_eq(pty.slave, 3,
                  "canonical FIONREAD counts VEOF-committed payload only");
    if (read_exact(pty.slave, buf, 3) != 0 || memcmp(buf, "abc", 3) != 0)
        fail("read VEOF-committed payload");
    expect_inq_eq(pty.slave, 0, "canonical FIONREAD == 0 after VEOF payload");

    /* VEOF on empty line signals EOF without queueing a byte. */
    if (write_all(pty.master, "\x04", 1) != 0)
        fail("write empty VEOF");
    sleep_ms(10);
    expect_inq_eq(pty.slave, 0,
                  "canonical FIONREAD == 0 for empty-line VEOF");
    ssize_t eof_read = read(pty.slave, buf, sizeof(buf));
    if (eof_read != 0) {
        fprintf(stderr, "FAIL: empty-line VEOF read returned %zd (errno=%d)\n",
                eof_read, errno);
        failures++;
    }

    if (write_all(pty.master, "xyz\n", 4) != 0)
        fail("write xyz line before TCIFLUSH");
    expect_inq_eq(pty.slave, 4, "canonical FIONREAD == 4 before TCIFLUSH");
    if (ioctl(pty.slave, TCFLSH, TCIFLUSH) != 0)
        fail("canonical slave TCIFLUSH");
    expect_inq_eq(pty.slave, 0, "canonical FIONREAD == 0 after TCIFLUSH");

    close_pty(&pty);
}

static void check_efault_and_console(void)
{
    struct pty_pair pty = {.master = -1, .slave = -1};

    if (open_pty(&pty, 0) != 0) {
        fail("open PTY for EFAULT check");
        close_pty(&pty);
        return;
    }

    int *bad_ptr = NULL;
    errno = 0;
    if (ioctl(pty.slave, FIONREAD, bad_ptr) != -1 || errno != EFAULT)
        fail("slave FIONREAD(NULL) must fail with EFAULT");

    errno = 0;
    if (ioctl(pty.slave, TIOCOUTQ, bad_ptr) != -1 || errno != EFAULT)
        fail("slave TIOCOUTQ(NULL) must fail with EFAULT");

    errno = 0;
    if (ioctl(pty.master, FIONREAD, bad_ptr) != -1 || errno != EFAULT)
        fail("master FIONREAD(NULL) must fail with EFAULT");

    errno = 0;
    if (ioctl(pty.master, TIOCOUTQ, bad_ptr) != -1 || errno != EFAULT)
        fail("master TIOCOUTQ(NULL) must fail with EFAULT");

    close_pty(&pty);

    if (isatty(STDIN_FILENO)) {
        int val = -1;
        if (ioctl(STDIN_FILENO, FIONREAD, &val) != 0 || val < 0)
            fail("stdin tty FIONREAD");
        val = -1;
        if (ioctl(STDIN_FILENO, TIOCOUTQ, &val) != 0 || val < 0)
            fail("stdin tty TIOCOUTQ");
    }
}

int main(void)
{
    check_raw_pty();
    check_canonical_pty();
    check_efault_and_console();

    if (failures != 0) {
        fprintf(stderr, "test-tty-inq-outq: %d failure(s)\n", failures);
        return 1;
    }
    puts("test-tty-inq-outq: PASS");
    return 0;
}
