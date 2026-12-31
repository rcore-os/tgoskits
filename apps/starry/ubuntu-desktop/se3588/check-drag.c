// Run only in an isolated, disposable desktop. XTest drags the decorated
// title of our own solid window. No screen contents are saved or transmitted.
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <inttypes.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

// The Ubuntu SDK provides the XTest runtime without development headers.
extern Bool XTestFakeButtonEvent(Display *, unsigned int, Bool, unsigned long);
extern Bool XTestFakeMotionEvent(Display *, int, int, int, unsigned long);

enum { WIDTH = 920, HEIGHT = 600, COLOR = 0xef179b, STEPS = 120 };

static uint64_t now_us(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000 + ts.tv_nsec / 1000;
}

// A valid scan line has exactly one uninterrupted run of WIDTH test pixels.
// The client background is static, so even a delayed frame has a valid run.
static bool picture(Display *d, int y, int *left)
{
    int width = DisplayWidth(d, DefaultScreen(d));
    XImage *image = XGetImage(d, DefaultRootWindow(d), 0, y, width, 1, AllPlanes, ZPixmap);
    if (!image)
        return false;
    int start = width, end = 0, count = 0;
    for (int i = 0; i < width; ++i) {
        if ((XGetPixel(image, i, 0) & 0xffffff) == COLOR) {
            if (!count)
                start = i;
            end = i + 1;
            ++count;
        }
    }
    XDestroyImage(image);
    *left = start;
    return count == WIDTH && end - start == WIDTH;
}

static bool title(Display *d, Window win, int *x, int *y)
{
    Window root = DefaultRootWindow(d), parent, child, root_ret, *children = NULL;
    unsigned count;
    if (!XQueryTree(d, win, &root_ret, &parent, &children, &count))
        return false;
    if (children)
        XFree(children);
    int wx, wy, left;
    if (parent == root || !XTranslateCoordinates(d, win, root, 0, 0, x, y, &child) ||
        *y < 10 || *y + HEIGHT > 1080 || *x < 0 || *x + WIDTH + 760 > 1920 ||
        !picture(d, *y + HEIGHT / 2, &left) || left != *x)
        return false;
    int mx = *x + WIDTH / 2, my = *y - 10;
    return XTranslateCoordinates(d, root, parent, mx, my, &wx, &wy, &child) &&
           wy >= 0 && XTranslateCoordinates(d, root, root, mx, my, &wx, &wy, &child) &&
           child == parent;
}

static bool drag(Display *d, bool sample)
{
    Window root = DefaultRootWindow(d), child, root_ret;
    int screen = DefaultScreen(d), px, py, wx, wy;
    unsigned state;
    if (!XQueryPointer(d, root, &root_ret, &child, &px, &py, &wx, &wy, &state) ||
        state || DisplayWidth(d, screen) != 1920 || DisplayHeight(d, screen) != 1080)
        return false;

    int x = 80, y = 250;
    Window win = XCreateSimpleWindow(d, root, x, y, WIDTH, HEIGHT, 0, 0, COLOR);
    XStoreName(d, win, "StarryOS drag check");
    XSizeHints hints = { .flags = USPosition, .x = x, .y = y };
    XSetWMNormalHints(d, win, &hints);
    XMapRaised(d, win);
    XSync(d, False);
    usleep(600000);
    XMoveWindow(d, win, x, y);
    XSync(d, False);
    usleep(300000);

    bool ok = false, down = false, moved = false;
    if (!title(d, win, &x, &y))
        goto done;
    int mx = x + WIDTH / 2, my = y - 10;
    if (!XTestFakeMotionEvent(d, screen, mx, my, 0))
        goto done;
    moved = true;
    if (!XTestFakeButtonEvent(d, 1, True, 0))
        goto done;
    down = true;
    XSync(d, False);
    usleep(70000);
    uint64_t start = now_us();
    int last = x, changes = 0, broken = 0, left = -1, expected = x;
    for (int i = 0; i < STEPS; ++i) {
        int step = i / 40 == 1 ? 39 - (i % 40) : (i % 40) + 1;
        int shift = step * 19;
        if (!XTestFakeMotionEvent(d, screen, mx + shift, my, 0))
            goto done;
        XFlush(d);
        expected = x + shift;
        if (sample) {
            // Reading back the root synchronizes the server. Keep this
            // separate from the unobserved 60 Hz input burst.
            usleep(16000);
            if (!picture(d, y + HEIGHT / 2, &left))
                ++broken;
            if (left != last)
                ++changes;
            last = left;
        } else {
            uint64_t target = start + (i + 1) * 16667ULL, now = now_us();
            if (target > now)
                usleep(target - now);
        }
    }
    uint64_t release = now_us();
    if (!XTestFakeButtonEvent(d, 1, False, 0))
        goto done;
    down = false;
    XSync(d, False);
    uint64_t synced = now_us();
    usleep(400000);
    int ax, ay;
    if (!XTranslateCoordinates(d, win, root, 0, 0, &ax, &ay, &child))
        goto done;
    bool complete = picture(d, y + HEIGHT / 2, &left) && left == ax &&
                    abs(ax - expected) <= 2 && ay == y;
    printf("DRAG %s steps=%d inject_us=%" PRIu64 " release_sync_us=%" PRIu64
           " changed=%d broken=%d final=%d expected=%d stripe=%d\n",
           sample ? "sample" : "burst", STEPS, release - start, synced - release,
           changes, broken, ax, expected, left);
    ok = complete && (!sample || (changes > 0 && !broken));

done:
    if (down)
        XTestFakeButtonEvent(d, 1, False, 0);
    if (moved)
        XTestFakeMotionEvent(d, screen, px, py, 0);
    XDestroyWindow(d, win);
    XSync(d, False);
    usleep(300000);
    return ok;
}

int main(void)
{
    setbuf(stdout, NULL);
    Display *d = XOpenDisplay(NULL);
    if (!d)
        return 1;
    int opcode, event, error;
    bool ok = XQueryExtension(d, "XTEST", &opcode, &event, &error) &&
              XGetSelectionOwner(d, XInternAtom(d, "_NET_WM_CM_S0", False)) != None &&
              drag(d, false) && drag(d, true);
    XCloseDisplay(d);
    if (ok)
        puts("DRAG passed");
    return ok ? 0 : 1;
}
