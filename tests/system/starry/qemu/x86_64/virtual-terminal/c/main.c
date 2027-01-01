// Exercise real open descriptions and process-mediated VT switches.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <unistd.h>

// The bare test sysroot has libc headers only. Keep the fixed x86_64
// UAPI layout from Linux v7.1 include/uapi/linux/{kd,vt}.h here.
enum {
    KDGKBTYPE = 0x4b33, KB_101 = 2,
    KDSETMODE = 0x4b3a, KDGETMODE = 0x4b3b, KDGKBMODE = 0x4b44, KDSKBMODE = 0x4b45,
    KD_TEXT = 0, KD_GRAPHICS = 1, K_UNICODE = 3, K_OFF = 4,
    VT_OPENQRY = 0x5600, VT_GETMODE = 0x5601, VT_SETMODE = 0x5602, VT_GETSTATE = 0x5603,
    VT_RELDISP = 0x5605, VT_ACTIVATE = 0x5606, VT_WAITACTIVE = 0x5607,
    VT_AUTO = 0, VT_PROCESS = 1, VT_ACKACQ = 2,
};
struct vt_stat { unsigned short v_active, v_signal, v_state; };
struct vt_mode { char mode, waitv; short relsig, acqsig, frsig; };

#define CHECK(expr) do { if (!(expr)) { \
    int error = errno; \
    printf("VT_ASSERT line=%d errno=%d: %s\n", __LINE__, error, #expr); \
    fflush(stdout); \
    printf("VT_FAILED line=%d errno=%d\n", __LINE__, error); \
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
    int first = open_tty("/dev/tty1"), available;
    CHECK(first >= 0);
    CHECK(VT(first, VT_OPENQRY, &available) == 0);
    CHECK(available == 2);
    int second = open_tty("/dev/tty2");
    CHECK(second >= 0);
    CHECK(VT(first, VT_GETSTATE, &state) == 0 && state.v_active == 1);
    CHECK((state.v_state & 7) == 7 && state.v_signal == 123);
    CHECK(VT(first, VT_ACTIVATE, 0) == -1 && errno == ENXIO);
    CHECK(VT(first, VT_GETSTATE, 0) == -1 && errno == EFAULT);
    CHECK(VT(first, TIOCGWINSZ, &ws) == 0 && ws.ws_col && ws.ws_row);
    unsigned char type[4] = {0, 1, 2, 3};
    CHECK(VT(first, KDGKBTYPE, type) == 0 && type[0] == KB_101 && type[1] == 1);
    CHECK(VT(first, KDGKBTYPE, 0) == -1 && errno == EFAULT);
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
    int another = open_tty("/dev/tty2");
    CHECK(another >= 0);
    CHECK(syscall(SYS_close, second) == 0);
    CHECK(VT(first, VT_OPENQRY, &available) == 0);
    CHECK(available == 3);
    CHECK(syscall(SYS_close, another) == 0);
    CHECK(VT(first, VT_OPENQRY, &available) == 0);
    CHECK(available == 2);
    CHECK(VT(first, VT_GETSTATE, &state) == 0 && (state.v_state & 7) == 3);
    CHECK(syscall(SYS_close, first) == 0);
    puts("VT_SESSION_PASSED");
    return 0;
}
