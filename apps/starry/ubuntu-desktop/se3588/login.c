// Single-seat lab greeter. No default credentials or Ubuntu account database.
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/keysym.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <time.h>

// The Ubuntu runtime SDK ships libsodium.so.23 without development headers.
extern int sodium_init(void);
extern void sodium_memzero(void *, size_t);
extern size_t crypto_pwhash_strbytes(void);
extern unsigned long long crypto_pwhash_opslimit_interactive(void);
extern size_t crypto_pwhash_memlimit_interactive(void);
extern int crypto_pwhash_str(char *, const char *, unsigned long long,
                             unsigned long long, size_t);
extern int crypto_pwhash_str_verify(const char *, const char *, unsigned long long);

#define ACCOUNT "/home/.login/verifier"
#define HOME "/home/starry"

static void label(Display *d, Window w, GC gc, int x, int y, const char *s)
{
    XDrawString(d, w, gc, x, y, s, strlen(s));
}

static int authenticate(Display *d)
{
    char hash[128] = {0}, input[65] = {0};
    if (sodium_init() < 0 || crypto_pwhash_strbytes() != sizeof(hash))
        return 1;
    puts("Greeter: loading account");
    int fd = open(ACCOUNT, O_RDONLY | O_NOFOLLOW);
    int enrolling = fd < 0;
    if (enrolling && errno != ENOENT)
        return 1;
    if (!enrolling) {
        if (read(fd, hash, sizeof(hash)) != sizeof(hash) || hash[127])
            return 1;
        close(fd);
    }
    int screen = DefaultScreen(d);
    Window w = XCreateSimpleWindow(d, RootWindow(d, screen),
        (DisplayWidth(d, screen)-520)/2, (DisplayHeight(d, screen)-240)/2,
        520, 240, 2, 0x509acd, 0x142339);
    GC gc = XCreateGC(d, w, 0, NULL);
    XSetForeground(d, gc, 0xffffff);
    XSelectInput(d, w, ExposureMask | KeyPressMask | ButtonPressMask);
    XMapRaised(d, w);
    XSetInputFocus(d, w, RevertToParent, CurrentTime);
    const char *message = "Use a test password only. Esc ends this boot.";
    size_t len = 0;
    puts(enrolling ? "Greeter: enrollment" : "Greeter: sign in");
    int redraw = 1;
    time_t retry = 0;
    for (;;) {
        if (redraw) {
            XClearWindow(d, w);
            label(d, w, gc, 36, 40, "StarryOS    /    Xfce                          SE3588");
            label(d, w, gc, 36, 83, enrolling ?
                "Create password for starry (8-64 printable ASCII characters)" :
                "Sign in as starry");
            XDrawRectangle(d, w, gc, 36, 100, 448, 36);
            label(d, w, gc, 36, 164, message);
            XDrawRectangle(d, w, gc, 335, 183, 149, 33);
            label(d, w, gc, 353, 204, enrolling ? "Create  [Enter]" : "Sign in [Enter]");
            redraw = 0;
        }
        XClearArea(d, w, 38, 102, 444, 32, False);
        char mask[65] = {0};
        memset(mask, '*', len);
        label(d, w, gc, 48, 123, mask);
        XEvent event;
        XNextEvent(d, &event);
        if (event.type == Expose) {
            redraw = 1;
            continue;
        }
        if (event.type == ButtonPress) {
            if (event.xbutton.x < 335 || event.xbutton.x > 484 ||
                event.xbutton.y < 183 || event.xbutton.y > 216)
                continue;
        } else if (event.type == KeyPress) {
            KeySym key;
            char buf[8];
            int count = XLookupString(&event.xkey, buf, sizeof(buf), &key, NULL);
            if (key == XK_Escape) {
                sodium_memzero(input, sizeof(input));
                return 2;
            }
            if (key == XK_BackSpace) {
                if (len) input[--len] = 0;
                continue;
            }
            if (key != XK_Return && key != XK_KP_Enter) {
                if (count == 1 && buf[0] >= 32 && buf[0] <= 126 && len < sizeof(input)-1)
                    input[len++] = buf[0];
                continue;
            }
        } else {
            continue;
        }
        redraw = 1;
        if (!len || time(NULL) < retry)
            continue;
        if (enrolling && len < 8) {
            message = "Too short. Start again with at least 8 characters.";
            sodium_memzero(input, sizeof(input));
            len = 0;
            continue;
        }
        XClearArea(d, w, 34, 144, 452, 30, False);
        label(d, w, gc, 36, 164, "Checking... Please wait.");
        XFlush(d);
        if (enrolling && !hash[0]) {
            if (crypto_pwhash_str(hash, input, len, crypto_pwhash_opslimit_interactive(),
                                  crypto_pwhash_memlimit_interactive()))
                return 1;
            message = "Repeat the password to confirm.";
        } else if (enrolling && crypto_pwhash_str_verify(hash, input, len)) {
            sodium_memzero(hash, sizeof(hash));
            message = "Passwords differ. Start again.";
        } else if (enrolling) {
            fd = open(ACCOUNT, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0600);
            if (fd < 0 || write(fd, hash, sizeof(hash)) != sizeof(hash) || fsync(fd) || close(fd))
                return 1;
            enrolling = 0;
            message = "Password created. Enter it again to sign in.";
            puts("Greeter: sign in");
        } else if (!crypto_pwhash_str_verify(hash, input, len)) {
            sodium_memzero(input, sizeof(input));
            sodium_memzero(hash, sizeof(hash));
            return 0;
        } else {
            puts("Greeter: sign in denied");
            message = "Incorrect password. Please try again.";
            retry = time(NULL) + 2;
        }
        sodium_memzero(input, sizeof(input));
        len = 0;
    }
}

int main(void)
{
    setbuf(stdout, NULL);
    if (AUTOLOGIN) {
        puts("Greeter: lab autologin");
    } else {
        puts("Greeter: opening display");
        Display *d = XOpenDisplay(NULL);
        if (!d)
            return 1;
        XKeyboardState keyboard;
        XGetKeyboardControl(d, &keyboard);
        XAutoRepeatOff(d);
        puts("Greeter: initializing authentication");
        int result = authenticate(d);
        if (keyboard.global_auto_repeat == AutoRepeatModeOn)
            XAutoRepeatOn(d);
        XCloseDisplay(d);
        if (result)
            return result;
    }
    if (setgroups(0, NULL) || setgid(1000) || setuid(1000) ||
        getuid() != 1000 || geteuid() != 1000 || getgid() != 1000 ||
        getegid() != 1000 || chdir(HOME)) {
        perror("Cannot start unprivileged session");
        return 1;
    }
    if (setenv("HOME", HOME, 1) || setenv("USER", "starry", 1) ||
        setenv("LOGNAME", "starry", 1) || setenv("XDG_CONFIG_HOME", HOME "/.config", 1) ||
        setenv("XDG_RUNTIME_DIR", "/run/user/1000", 1)) return 1;
    puts("Greeter: signed in uid=1000 gid=1000");
    execl("/usr/bin/dbus-run-session", "dbus-run-session", "--", "/bin/sh", "/session.sh", NULL);
    perror("dbus-run-session");
    return 1;
}
