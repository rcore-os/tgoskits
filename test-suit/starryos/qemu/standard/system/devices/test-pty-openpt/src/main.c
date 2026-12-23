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

static int check_burst_output(int master, int slave)
{
    enum { BURST_BYTES = 16384 };
    unsigned char tx[BURST_BYTES];
    unsigned char rx[BURST_BYTES];

    struct termios raw;
    if (tcgetattr(slave, &raw) != 0) {
        FAIL("tcgetattr before burst write");
        return 1;
    }
    raw.c_oflag &= ~OPOST;
    if (tcsetattr(slave, TCSANOW, &raw) != 0 ||
        fcntl(master, F_SETFL, O_NONBLOCK) != 0) {
        FAIL("configure raw slave / nonblocking master for burst write");
        return 1;
    }

    for (size_t i = 0; i < BURST_BYTES; i++) {
        tx[i] = (unsigned char)((i * 131U + 17U) & 0xffU);
    }

    ssize_t written = syscall(SYS_write, slave, tx, sizeof(tx));
    if (written != (ssize_t)sizeof(tx)) {
        printf("PTY_FAIL: burst write returned %zd (expected %zu, errno=%d)\n",
               written, sizeof(tx), errno);
        return 1;
    }

    size_t total_read = 0;
    while (total_read < sizeof(rx)) {
        ssize_t n = syscall(SYS_read, master, rx + total_read, sizeof(rx) - total_read);
        if (n > 0) {
            total_read += (size_t)n;
            continue;
        }
        printf("PTY_FAIL: burst read truncated at %zu/%zu bytes (rc=%zd errno=%d)\n",
               total_read, sizeof(rx), n, errno);
        return 1;
    }
    if (memcmp(tx, rx, sizeof(tx)) != 0) {
        printf("PTY_FAIL: burst payload corrupted across slave->master ring\n");
        return 1;
    }
    PASS("16 KiB full-screen TUI burst preserves all bytes without discard");
    return 0;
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
    int lock_failed = check_pty_lock_state(master, slave_name, slave);
    int sid_failed = check_tiocgsid(master, slave);
    int burst_failed = settings_failed ? 0 : check_burst_output(master, slave);
    close(slave);
    close(master);
    if (settings_failed || lock_failed || sid_failed || burst_failed) return 1;
    printf("PTY_ALL_PASSED\n");
    return 0;
}
