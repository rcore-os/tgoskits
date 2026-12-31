// This probe runs as PID 1 in a RAM-only StarryOS image.
#include <fcntl.h>
#include <linux/fb.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/reboot.h>
#include <unistd.h>

static int draw(int fd)
{
    struct fb_var_screeninfo v = {0};
    struct fb_fix_screeninfo f = {0};
    if (ioctl(fd, FBIOGET_VSCREENINFO, &v) || ioctl(fd, FBIOGET_FSCREENINFO, &f)) {
        perror("framebuffer info");
        return 1;
    }
    printf("FB %ux%u bpp=%u pitch=%u size=%u\n", v.xres, v.yres,
           v.bits_per_pixel, f.line_length, f.smem_len);
    const int panel = v.xres == 1200 && v.yres == 1920;
    const int hdmi = v.xres == 1920 && v.yres == 1080;
    if ((!panel && !hdmi) || v.bits_per_pixel != 32 ||
        f.line_length != v.xres * 4 || f.smem_len < f.line_length * v.yres ||
        v.red.offset != 16 || v.green.offset != 8 || v.blue.offset != 0)
        return 1;

    const uint32_t colors[] = {0xffffff, 0xffff00, 0x00ffff, 0x00ff00,
                               0xff00ff, 0xff0000, 0x0000ff, 0x202020};
    size_t len = f.line_length * v.yres;
    uint32_t *frame = malloc(len);
    uint32_t *copy = malloc(len);
    int failed = 1;
    if (!frame || !copy)
        goto out;
    for (unsigned y = 0; y < v.yres; y++) {
        for (unsigned x = 0; x < v.xres; x++) {
            frame[y * v.xres + x] = y < v.yres * 3 / 4
                ? colors[x * 8 / v.xres] : 0x010101 * (x * 255 / (v.xres - 1));
        }
    }
    if (write(fd, frame, len) != (ssize_t)len)
        goto out;
    sleep(2);
    if (pread(fd, copy, len, 0) == (ssize_t)len && !memcmp(frame, copy, len))
        failed = 0;
out:
    free(copy);
    free(frame);
    return failed;
}

int main(void)
{
    setbuf(stdout, NULL);
    puts("SE3588 display probe: userspace");
    int fd = open("/dev/fb0", O_RDWR);
    if (fd < 0)
        perror("/dev/fb0");
    int failed = fd < 0 || draw(fd);
    if (fd >= 0)
        close(fd);
    puts(failed ? "SE3588 FB FAILED" : "SE3588 FB READBACK OK");
    sleep(failed ? 3 : 120);
    puts("SE3588 display probe: restarting");
    reboot(RB_AUTOBOOT);
    perror("reboot");
    for (;;)
        pause();
}
