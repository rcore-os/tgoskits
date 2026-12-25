// Exercise real open descriptions and process-mediated VT switches.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/kd.h>
#include <linux/vt.h>
#include <signal.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { \
    printf("VT_FAILED line=%d errno=%d\n", __LINE__, errno); \
    return 1; \
} } while (0)
#define VT(fd, op, arg) syscall(SYS_ioctl, fd, op, arg)

static int open_tty(const char *path) {
    return syscall(SYS_openat, AT_FDCWD, path, O_RDWR | O_NOCTTY, 0);
}

int main(void) {
    struct vt_stat state = { .v_signal = 123 };
    struct vt_mode mode = { .mode = VT_PROCESS, .relsig = SIGUSR1,
                            .acqsig = SIGUSR2, .frsig = SIGTERM };
    struct vt_mode actual;
    struct winsize ws;
    sigset_t signals;
    sigemptyset(&signals);
    sigaddset(&signals, SIGUSR1);
    sigaddset(&signals, SIGUSR2);
    CHECK(sigprocmask(SIG_BLOCK, &signals, NULL) == 0);
    int first = open_tty("/dev/tty1"), second = open_tty("/dev/tty2");
    CHECK(first >= 0 && second >= 0);
    CHECK(VT(first, VT_GETSTATE, &state) == 0 && state.v_active == 1);
    CHECK((state.v_state & 7) == 7 && state.v_signal == 123);
    CHECK(VT(first, VT_ACTIVATE, 0) == -1 && errno == ENXIO);
    CHECK(VT(first, VT_GETSTATE, 0) == -1 && errno == EFAULT);
    CHECK(VT(first, TIOCGWINSZ, &ws) == 0 && ws.ws_col && ws.ws_row);
    int keyboard, display;
    CHECK(VT(first, KDGKBMODE, &keyboard) == 0 && keyboard == K_UNICODE);
    CHECK(VT(first, KDSKBMODE, K_OFF) == 0);
    CHECK(VT(first, KDSETMODE, KD_GRAPHICS) == 0);
    CHECK(VT(first, KDGETMODE, &display) == 0 && display == KD_GRAPHICS);
    CHECK(VT(first, KDSETMODE, KD_TEXT) == 0);
    CHECK(VT(first, KDSKBMODE, keyboard) == 0);
    int alias = open_tty("/dev/tty0");
    CHECK(alias >= 0 && VT(first, VT_SETMODE, &mode) == 0);
    CHECK(VT(alias, VT_GETMODE, &actual) == 0 && actual.mode == VT_PROCESS && !actual.frsig);
    CHECK(VT(first, VT_ACTIVATE, 2) == 0);
    int sig;
    CHECK(sigwait(&signals, &sig) == 0 && sig == SIGUSR1);
    CHECK(VT(alias, VT_RELDISP, 0) == 0);
    CHECK(VT(second, VT_GETSTATE, &state) == 0 && state.v_active == 1);
    CHECK(VT(first, VT_ACTIVATE, 2) == 0);
    CHECK(sigwait(&signals, &sig) == 0 && sig == SIGUSR1);
    CHECK(VT(alias, VT_RELDISP, 1) == 0);
    CHECK(VT(second, VT_WAITACTIVE, 2) == 0);
    CHECK(VT(alias, VT_GETMODE, &actual) == 0 && actual.mode == VT_PROCESS);
    CHECK(VT(second, VT_GETSTATE, &state) == 0 && state.v_active == 2);
    CHECK(syscall(SYS_write, second, "tty2\n", 5) == 5);
    CHECK(VT(second, VT_ACTIVATE, 1) == 0);
    CHECK(sigwait(&signals, &sig) == 0 && sig == SIGUSR2);
    CHECK(VT(first, VT_RELDISP, VT_ACKACQ) == 0);
    mode.mode = VT_AUTO;
    CHECK(VT(first, VT_SETMODE, &mode) == 0);
    CHECK(VT(first, VT_RELDISP, VT_ACKACQ) == -1 && errno == EINVAL);
    CHECK(syscall(SYS_close, alias) == 0);
    CHECK(syscall(SYS_close, second) == 0);
    CHECK(syscall(SYS_close, first) == 0);
    puts("VT_SESSION_PASSED");
    return 0;
}
