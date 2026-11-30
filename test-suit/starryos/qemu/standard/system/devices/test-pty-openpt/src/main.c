/*
 * Focused StarryOS PTY diagnostic: test /dev/ptmx open + grantpt/unlockpt.
 *
 * Nix uses open("/dev/ptmx") → grantpt() → unlockpt() → ptsname() → open(slave)
 * to create pseudo-terminals for builder processes. If any of these fail,
 * the builder process never starts.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <poll.h>
#include <termios.h>
#include <unistd.h>

#define PASS(msg)  printf("PTY_PASS: %s\n", msg)
#define FAIL(msg)  printf("PTY_FAIL: %s (errno=%d: %s)\n", msg, errno, strerror(errno))
#define DIAG(msg)  printf("PTY_DIAG: %s\n", msg)

static int check_initial_termios(int slave)
{
    struct termios initial;
    if (tcgetattr(slave, &initial) != 0) {
        FAIL("read initial PTY settings");
        return 1;
    }
    if (initial.c_cc[VSTART] != 0x11 || initial.c_cc[VSTOP] != 0x13 ||
        initial.c_cc[VMIN] != 1 || initial.c_cc[VTIME] != 0) {
        printf("PTY_FAIL: initial VSTART=%u VSTOP=%u VMIN=%u VTIME=%u\n",
               initial.c_cc[VSTART], initial.c_cc[VSTOP],
               initial.c_cc[VMIN], initial.c_cc[VTIME]);
        return 1;
    }
    initial.c_lflag &= ~ICANON;
    if (tcsetattr(slave, TCSANOW, &initial) != 0 ||
        fcntl(slave, F_SETFL, O_NONBLOCK) != 0) {
        FAIL("use default VMIN after leaving canonical mode");
        return 1;
    }
    char byte;
    errno = 0;
    if (syscall(SYS_read, slave, &byte, 1) != -1 || errno != EAGAIN) {
        FAIL("default VMIN waits for input rather than returning EOF");
        return 1;
    }
    PASS("initial flow characters and raw-mode minimum match Linux");
    return 0;
}

static int packet_failures;
#define PACKET_CHECK(ok, msg) do { \
    if (ok) { PASS(msg); } else { FAIL(msg); packet_failures++; } \
} while (0)

static void expect_packet_status(int master, unsigned char expected, const char *message)
{
    struct pollfd ready = {.fd = master, .events = POLLIN | POLLPRI};
    int count = poll(&ready, 1, 2000);
    PACKET_CHECK(count == 1 && (ready.revents & (POLLIN | POLLPRI)) == (POLLIN | POLLPRI),
                 "control packet has normal and priority readiness");
    unsigned char bytes[16];
    ssize_t size = syscall(SYS_read, master, bytes, sizeof(bytes));
    PACKET_CHECK(size == 1 && bytes[0] == expected, message);
    ready.events = POLLPRI;
    PACKET_CHECK(poll(&ready, 1, 0) == 0, "reading the status clears priority readiness");
}

static int test_packet_mode(int master, int slave)
{
    struct termios initial;
    if (tcgetattr(slave, &initial) != 0) return 1;
    initial.c_iflag |= IXON;
    initial.c_cc[VSTART] = 0x11;
    initial.c_cc[VSTOP] = 0x13;
    if (tcsetattr(slave, TCSANOW, &initial) != 0) return 1;
    int enabled = 1;
    if (syscall(SYS_ioctl, master, TIOCPKT, &enabled) != 0) {
        FAIL("enable PTY packet mode");
        return 1;
    }
    PACKET_CHECK(fcntl(master, F_SETFL, O_NONBLOCK) == 0, "use bounded nonblocking packet reads");
    int state = 0;
    PACKET_CHECK(syscall(SYS_ioctl, master, TIOCGPKT, &state) == 0 && state == 1,
                 "query enabled packet mode");
    errno = 0;
    PACKET_CHECK(syscall(SYS_ioctl, slave, TIOCPKT, &enabled) == -1 && errno == ENOTTY,
                 "only the PTY master accepts packet mode");
    errno = 0;
    PACKET_CHECK(syscall(SYS_ioctl, master, TIOCPKT, NULL) == -1 && errno == EFAULT,
                 "invalid mode pointer is rejected");
    PACKET_CHECK(syscall(SYS_ioctl, master, TIOCGPKT, &state) == 0 && state == 1,
                 "failed ioctl preserves packet mode");

    unsigned char bytes[16];
    PACKET_CHECK(syscall(SYS_write, slave, "A", 1) == 1, "write terminal output");
    ssize_t size = syscall(SYS_read, master, bytes, sizeof(bytes));
    PACKET_CHECK(size == 2 && bytes[0] == TIOCPKT_DATA && bytes[1] == 'A',
                 "each output read starts with a data header");
    PACKET_CHECK(syscall(SYS_write, slave, "B", 1) == 1, "write for a short packet read");
    size = syscall(SYS_read, master, bytes, 1);
    PACKET_CHECK(size == 1 && bytes[0] == TIOCPKT_DATA, "one-byte read returns only the header");
    size = syscall(SYS_read, master, bytes, sizeof(bytes));
    PACKET_CHECK(size == 2 && bytes[0] == TIOCPKT_DATA && bytes[1] == 'B',
                 "header-only read preserves terminal output");

    PACKET_CHECK(syscall(SYS_write, slave, "C", 1) == 1, "queue output before input flush");
    PACKET_CHECK(syscall(SYS_ioctl, slave, TCFLSH, TCIFLUSH) == 0, "flush slave input");
    PACKET_CHECK(syscall(SYS_read, master, bytes, 0) == 0, "zero-length read preserves pending status");
    PACKET_CHECK(syscall(SYS_ioctl, master, TIOCPKT, &enabled) == 0,
                 "enabling an enabled mode preserves pending status");
    expect_packet_status(master, TIOCPKT_FLUSHREAD, "input flush has priority over output");
    size = syscall(SYS_read, master, bytes, sizeof(bytes));
    PACKET_CHECK(size == 2 && bytes[0] == TIOCPKT_DATA && bytes[1] == 'C',
                 "control read leaves the output queued");
    PACKET_CHECK(syscall(SYS_ioctl, slave, TCFLSH, TCOFLUSH) == 0, "flush slave output");
    expect_packet_status(master, TIOCPKT_FLUSHWRITE, "output flush reports FLUSHWRITE");
    PACKET_CHECK(syscall(SYS_ioctl, slave, TCFLSH, TCIOFLUSH) == 0, "flush both directions");
    expect_packet_status(master, TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE,
                         "pending flush flags are combined");

    struct termios term;
    PACKET_CHECK(tcgetattr(slave, &term) == 0, "read terminal settings");
    term.c_iflag &= ~IXON;
    PACKET_CHECK(tcsetattr(slave, TCSANOW, &term) == 0, "disable standard flow characters");
    expect_packet_status(master, TIOCPKT_NOSTOP, "settings report NOSTOP");
    term.c_iflag |= IXON;
    term.c_cc[VSTART] = 0x11;
    term.c_cc[VSTOP] = 0x13;
    PACKET_CHECK(tcsetattr(slave, TCSANOW, &term) == 0, "restore standard flow characters");
    expect_packet_status(master, TIOCPKT_DOSTOP, "settings report DOSTOP");
    term.c_lflag |= EXTPROC;
    PACKET_CHECK(tcsetattr(slave, TCSANOW, &term) == 0, "enable external input processing");
    expect_packet_status(master, TIOCPKT_IOCTL, "external processing settings report IOCTL");
    term.c_lflag &= ~EXTPROC;
    PACKET_CHECK(tcsetattr(slave, TCSANOW, &term) == 0, "disable external input processing");
    expect_packet_status(master, TIOCPKT_IOCTL, "leaving external processing reports IOCTL");

    enabled = 0;
    PACKET_CHECK(syscall(SYS_ioctl, master, TIOCPKT, &enabled) == 0, "disable packet mode");
    PACKET_CHECK(syscall(SYS_ioctl, master, TIOCGPKT, &state) == 0 && state == 0,
                 "query disabled packet mode");
    PACKET_CHECK(syscall(SYS_write, slave, "D", 1) == 1, "write without packet mode");
    size = syscall(SYS_read, master, bytes, sizeof(bytes));
    PACKET_CHECK(size == 1 && bytes[0] == 'D', "disabled mode returns unframed output");
    return packet_failures != 0;
}

int main(void)
{
    /* 1. Check if /dev/ptmx exists */
    struct stat st;
    if (stat("/dev/ptmx", &st) != 0) {
        FAIL("stat /dev/ptmx");
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    if (!S_ISCHR(st.st_mode)) {
        printf("PTY_FAIL: /dev/ptmx is not a character device (mode=0%o)\n", st.st_mode);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    PASS("stat /dev/ptmx is char dev");

    /* 2. Open /dev/ptmx */
    int master = open("/dev/ptmx", O_RDWR | O_NOCTTY);
    if (master < 0) {
        FAIL("open /dev/ptmx O_RDWR|O_NOCTTY");
        /* Also try without O_NOCTTY */
        master = open("/dev/ptmx", O_RDWR);
        if (master >= 0) {
            DIAG("open /dev/ptmx O_RDWR succeeded (O_NOCTTY failed)");
        } else {
            printf("PTY_FAIL: open /dev/ptmx O_RDWR also failed (errno=%d: %s)\n",
                   errno, strerror(errno));
            printf("PTY_DIAG_COMPLETE\n");
            return 1;
        }
    }
    PASS("open /dev/ptmx");

    /* 3. grantpt() */
    if (grantpt(master) != 0) {
        FAIL("grantpt");
        close(master);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    PASS("grantpt");

    /* 4. unlockpt() */
    if (unlockpt(master) != 0) {
        FAIL("unlockpt");
        close(master);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    PASS("unlockpt");

    /* 5. ptsname() */
    char *slave_name = ptsname(master);
    if (slave_name == NULL) {
        FAIL("ptsname");
        close(master);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    printf("PTY_PASS: ptsname = %s\n", slave_name);

    /* 6. Open the slave */
    int slave = open(slave_name, O_RDWR | O_NOCTTY);
    if (slave < 0) {
        /* Try without O_NOCTTY */
        slave = open(slave_name, O_RDWR);
    }
    if (slave < 0) {
        FAIL("open slave pty");
        close(master);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    PASS("open slave pty");

    /* 7. Check /dev/pts/ directory */
    if (stat("/dev/pts/", &st) != 0) {
        DIAG("stat /dev/pts/ failed — devpts may not be mounted");
    } else {
        PASS("stat /dev/pts/ exists");
    }

    int settings_failed = check_initial_termios(slave);
    int packet_failed = test_packet_mode(master, slave);
    close(slave);
    close(master);
    if (settings_failed || packet_failed) return 1;
    printf("PTY_ALL_PASSED\n");
    return 0;
}
