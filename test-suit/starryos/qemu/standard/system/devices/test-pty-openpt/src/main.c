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
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <poll.h>
#include <sys/wait.h>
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

/* A PTY has no addressable offset, but v2's -1 offset requests stream I/O. */
static int check_positioned_io(int master, int slave)
{
    struct termios saved, raw;
    int master_flags = fcntl(master, F_GETFL);
    int slave_flags = fcntl(slave, F_GETFL);
    if (master_flags < 0 || slave_flags < 0 || tcgetattr(slave, &saved) != 0) {
        FAIL("save PTY settings for positioned I/O");
        return 1;
    }
    raw = saved;
    cfmakeraw(&raw);
    int failed = 0;
    if (tcsetattr(slave, TCSANOW, &raw) != 0 ||
        fcntl(master, F_SETFL, master_flags | O_NONBLOCK) != 0 ||
        fcntl(slave, F_SETFL, slave_flags | O_NONBLOCK) != 0) {
        FAIL("configure raw nonblocking PTY");
        failed = 1;
        goto restore;
    }

    int endpoints[] = {master, slave};
    for (int i = 0; i < 2; i++) {
        int fd = endpoints[i], peer = endpoints[1 - i];
        char input = 'X', output = 'Y';
        struct iovec in = {.iov_base = &input, .iov_len = 1};
        struct iovec out = {.iov_base = &output, .iov_len = 1};
        if (write(peer, &output, 1) != 1) {
            FAIL("queue PTY input");
            failed = 1;
            break;
        }
        struct pollfd ready = {.fd = fd, .events = POLLIN};
        if (poll(&ready, 1, 2000) != 1) {
            FAIL("wait for PTY input");
            failed = 1;
            break;
        }

#define EXPECT_ESPIPE(call) do { \
    errno = 0; \
    long result = (call); \
    if (result != -1 || errno != ESPIPE) { \
        printf("PTY_FAIL: %s on endpoint %d returned %ld errno=%d\n", \
               #call, i, result, errno); \
        failed = 1; \
    } \
} while (0)
        EXPECT_ESPIPE(syscall(SYS_pread64, fd, &input, 1, 0L));
        EXPECT_ESPIPE(syscall(SYS_pwrite64, fd, &output, 1, 0L));
        EXPECT_ESPIPE(syscall(SYS_preadv, fd, &in, 1, 0L, 0L));
        EXPECT_ESPIPE(syscall(SYS_pwritev, fd, &out, 1, 0L, 0L));
        EXPECT_ESPIPE(syscall(SYS_preadv2, fd, &in, 1, 0L, 0L, 0));
        EXPECT_ESPIPE(syscall(SYS_pwritev2, fd, &out, 1, 0L, 0L, 0));
        EXPECT_ESPIPE(syscall(SYS_pread64, fd, NULL, 0, 0L));
        EXPECT_ESPIPE(syscall(SYS_pwrite64, fd, NULL, 0, 0L));
        EXPECT_ESPIPE(syscall(SYS_preadv2, fd, NULL, 0, 0L, 0L, 0));
        EXPECT_ESPIPE(syscall(SYS_pwritev2, fd, NULL, 0, 0L, 0L, 0));
        EXPECT_ESPIPE(syscall(SYS_preadv, fd, NULL, 1, 0L, 0L));
        EXPECT_ESPIPE(syscall(SYS_pwritev, fd, NULL, 1, 0L, 0L));
        EXPECT_ESPIPE(syscall(SYS_preadv2, fd, &in, 1, 0L, 0L, 0x80000000U));
        EXPECT_ESPIPE(syscall(SYS_pwritev2, fd, &out, 1, 0L, 0L, 0x80000000U));
#undef EXPECT_ESPIPE

        if (input != 'X' ||
            syscall(SYS_preadv2, fd, &in, 1, -1L, -1L, 0) != 1 ||
            input != 'Y') {
            FAIL("positioned reads preserve queued input for stream reads");
            failed = 1;
        }
        ready.fd = peer;
        if (poll(&ready, 1, 0) != 0) {
            FAIL("rejected positioned writes leave peer queue empty");
            failed = 1;
        }
        if (syscall(SYS_pwritev2, fd, &out, 1, -1L, -1L, 0) != 1 ||
            poll(&ready, 1, 2000) != 1 ||
            read(peer, &input, 1) != 1 || input != 'Y') {
            FAIL("v2 offset -1 supports stream writes");
            failed = 1;
        }
        if (failed) break;
    }

restore:
    if (tcsetattr(slave, TCSANOW, &saved) != 0) {
        FAIL("restore PTY termios after positioned I/O");
        failed = 1;
    }
    if (fcntl(master, F_SETFL, master_flags) != 0 ||
        fcntl(slave, F_SETFL, slave_flags) != 0) {
        FAIL("restore PTY flags after positioned I/O");
        failed = 1;
    }
    /* /dev/null also has no advancing cursor, but accepts positioned I/O. */
    int null_fd = open("/dev/null", O_RDWR);
    char byte = 'N';
    struct iovec vector = {.iov_base = &byte, .iov_len = 1};
    if (null_fd < 0 ||
        syscall(SYS_pread64, null_fd, &byte, 1, 0L) != 0 ||
        syscall(SYS_pwrite64, null_fd, &byte, 1, 0L) != 1 ||
        syscall(SYS_preadv, null_fd, &vector, 1, 0L, 0L) != 0 ||
        syscall(SYS_pwritev, null_fd, &vector, 1, 0L, 0L) != 1) {
        FAIL("positioned I/O remains supported on /dev/null");
        failed = 1;
    }
    if (null_fd >= 0 && close(null_fd) != 0) {
        FAIL("close /dev/null");
        failed = 1;
    }
    if (!failed) PASS("PTY positioned I/O rejects offsets and preserves stream I/O");
    return failed;
}

static int check_pty_lock_state(int master, const char *slave_name, int slave)
{
    int locked = -1;
    errno = 0;
    if (ioctl(master, TIOCGPTLCK, &locked) != 0 || locked != 0) {
        FAIL("TIOCGPTLCK after unlockpt should report 0");
        return 1;
    }

    int relock = 42;
    errno = 0;
    if (ioctl(master, TIOCSPTLCK, &relock) != 0) {
        FAIL("TIOCSPTLCK(42) re-lock master");
        return 1;
    }
    locked = -1;
    errno = 0;
    if (ioctl(master, TIOCGPTLCK, &locked) != 0 || locked != 1) {
        FAIL("TIOCGPTLCK after non-zero TIOCSPTLCK should normalize to 1");
        return 1;
    }

    errno = 0;
    int denied = open(slave_name, O_RDWR | O_NOCTTY);
    if (denied >= 0 || errno != EIO) {
        if (denied >= 0) {
            close(denied);
        }
        FAIL("open slave while re-locked should fail with EIO");
        return 1;
    }

    int unlock = 0;
    errno = 0;
    if (ioctl(master, TIOCSPTLCK, &unlock) != 0) {
        FAIL("TIOCSPTLCK(0) re-unlock master");
        return 1;
    }
    int reopened = open(slave_name, O_RDWR | O_NOCTTY);
    if (reopened < 0) {
        FAIL("open slave after re-unlock");
        return 1;
    }
    close(reopened);

    errno = 0;
    if (ioctl(slave, TIOCGPTLCK, &locked) != -1 || errno != ENOTTY) {
        FAIL("TIOCGPTLCK on slave should fail with ENOTTY");
        return 1;
    }
    errno = 0;
    if (ioctl(slave, TIOCSPTLCK, &unlock) != -1 || errno != ENOTTY) {
        FAIL("TIOCSPTLCK on slave should fail with ENOTTY");
        return 1;
    }
    errno = 0;
    if (ioctl(slave, TIOCSPTLCK, (void *)0) != -1 || errno != ENOTTY) {
        FAIL("TIOCSPTLCK(NULL) on slave should fail with ENOTTY");
        return 1;
    }
    unsigned int slave_ptn = 0;
    errno = 0;
    if (ioctl(slave, TIOCGPTN, &slave_ptn) != -1 || errno != ENOTTY) {
        FAIL("TIOCGPTN on slave should fail with ENOTTY");
        return 1;
    }

    PASS("PTY lock toggling and master-only ioctls match Linux");
    return 0;
}

static int check_tiocgsid(int master, int slave)
{
    pid_t sid = -1;
    errno = 0;
    if (ioctl(master, TIOCGSID, &sid) != -1 || errno != ENOTTY) {
        FAIL("TIOCGSID on master without session should fail with ENOTTY");
        return 1;
    }
    errno = 0;
    if (ioctl(slave, TIOCGSID, &sid) != -1 || errno != ENOTTY) {
        FAIL("TIOCGSID on slave without session should fail with ENOTTY");
        return 1;
    }
    errno = 0;
    if (ioctl(master, TIOCGSID, (void *)0) != -1 || errno != ENOTTY) {
        FAIL("TIOCGSID(NULL) on master without session should fail with ENOTTY");
        return 1;
    }
    errno = 0;
    if (ioctl(slave, TIOCGSID, (void *)0) != -1 || errno != ENOTTY) {
        FAIL("TIOCGSID(NULL) on slave without session should fail with ENOTTY");
        return 1;
    }

    int child_to_parent[2];
    int parent_to_child[2];
    if (pipe(child_to_parent) != 0 || pipe(parent_to_child) != 0) {
        FAIL("pipe for TIOCGSID");
        return 1;
    }

    fflush(stdout);
    pid_t child = fork();
    if (child < 0) {
        FAIL("fork for TIOCGSID");
        close(child_to_parent[0]);
        close(child_to_parent[1]);
        close(parent_to_child[0]);
        close(parent_to_child[1]);
        return 1;
    }

    if (child == 0) {
        close(child_to_parent[0]);
        close(parent_to_child[1]);

        pid_t my_sid = setsid();
        if (my_sid <= 0 || ioctl(slave, TIOCSCTTY, 0) != 0) {
            _exit(10);
        }

        pid_t got = tcgetsid(slave);
        if (got != my_sid) {
            _exit(11);
        }
        errno = 0;
        if (ioctl(slave, TIOCGSID, (void *)0) != -1 || errno != EFAULT) {
            _exit(12);
        }
        if (tcgetsid(master) != my_sid) {
            _exit(13);
        }

        char ready = '1';
        if (write(child_to_parent[1], &ready, 1) != 1) {
            _exit(14);
        }
        char go = 0;
        if (read(parent_to_child[0], &go, 1) != 1) {
            _exit(15);
        }

        signal(SIGHUP, SIG_IGN);
        if (ioctl(slave, TIOCNOTTY, 0) != 0) {
            _exit(16);
        }
        errno = 0;
        if (tcgetsid(slave) != -1 || errno != ENOTTY) {
            _exit(17);
        }

        ready = '2';
        if (write(child_to_parent[1], &ready, 1) != 1) {
            _exit(18);
        }
        _exit(0);
    }

    close(child_to_parent[1]);
    close(parent_to_child[0]);

    int failed = 0;
    char msg = 0;
    if (read(child_to_parent[0], &msg, 1) != 1 || msg != '1') {
        FAIL("wait for TIOCGSID child attach");
        failed = 1;
    } else {
        errno = 0;
        pid_t got = tcgetsid(master);
        if (got != child) {
            FAIL("parent tcgetsid(master) should return child's session id");
            failed = 1;
        }
        errno = 0;
        if (ioctl(master, TIOCGSID, (void *)0) != -1 || errno != EFAULT) {
            FAIL("parent TIOCGSID(NULL) on attached master should fail with EFAULT");
            failed = 1;
        }
        errno = 0;
        if (tcgetsid(slave) != -1 || errno != ENOTTY) {
            FAIL("parent tcgetsid(slave) outside session should fail with ENOTTY");
            failed = 1;
        }
        errno = 0;
        if (ioctl(slave, TIOCGSID, (void *)0) != -1 || errno != ENOTTY) {
            FAIL("parent TIOCGSID(NULL) on non-ctty slave should fail with ENOTTY");
            failed = 1;
        }

        char go = 'g';
        if (write(parent_to_child[1], &go, 1) != 1) {
            FAIL("signal TIOCGSID child to detach");
            failed = 1;
        } else if (read(child_to_parent[0], &msg, 1) != 1 || msg != '2') {
            FAIL("wait for TIOCGSID child detach");
            failed = 1;
        } else {
            errno = 0;
            if (tcgetsid(master) != -1 || errno != ENOTTY) {
                FAIL("parent tcgetsid(master) after TIOCNOTTY should fail with ENOTTY");
                failed = 1;
            }
        }
    }

    close(child_to_parent[0]);
    close(parent_to_child[1]);

    int status = 0;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("PTY_FAIL: TIOCGSID child failed (status=0x%x, exit=%d)\n",
               status, WIFEXITED(status) ? WEXITSTATUS(status) : -1);
        failed = 1;
    }

    if (!failed) {
        PASS("TIOCGSID / tcgetsid matches Linux");
    }
    return failed;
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

    /* 2b. Verify newly allocated slave starts locked and rejects open() with EIO */
    unsigned int pty_num = ~0U;
    if (ioctl(master, TIOCGPTN, &pty_num) != 0) {
        FAIL("TIOCGPTN on master");
        close(master);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    int initial_lock = -1;
    errno = 0;
    if (ioctl(master, TIOCGPTLCK, &initial_lock) != 0 || initial_lock != 1) {
        FAIL("TIOCGPTLCK initial state should be 1");
        close(master);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    char locked_path[64];
    snprintf(locked_path, sizeof(locked_path), "/dev/pts/%u", pty_num);
    errno = 0;
    int locked_slave = open(locked_path, O_RDWR | O_NOCTTY);
    if (locked_slave >= 0 || errno != EIO) {
        if (locked_slave >= 0) {
            close(locked_slave);
        }
        FAIL("open locked slave before unlockpt should fail with EIO");
        close(master);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    errno = 0;
    if (ioctl(master, TIOCSPTLCK, (void *)0) != -1 || errno != EFAULT) {
        FAIL("TIOCSPTLCK(NULL) on master should fail with EFAULT");
        close(master);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    errno = 0;
    if (ioctl(master, TIOCGPTLCK, (void *)0) != -1 || errno != EFAULT) {
        FAIL("TIOCGPTLCK(NULL) on master should fail with EFAULT");
        close(master);
        printf("PTY_DIAG_COMPLETE\n");
        return 1;
    }
    PASS("initial PTY slave lock and fault handling");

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
    int positioned_failed = check_positioned_io(master, slave);
    int lock_failed = positioned_failed ? 0 : check_pty_lock_state(master, slave_name, slave);
    int sid_failed = positioned_failed ? 0 : check_tiocgsid(master, slave);
    close(slave);
    close(master);
    if (settings_failed || packet_failed || positioned_failed || lock_failed || sid_failed) return 1;
    printf("PTY_ALL_PASSED\n");
    return 0;
}
