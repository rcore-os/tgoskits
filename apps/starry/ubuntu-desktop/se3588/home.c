// Mount only a provisioned SE3588 home image. Never format a board device.
#include <errno.h>
#include <fcntl.h>
#include <linux/loop.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

#define OUTER "/run/starry-disk/ubuntu"
#define IMAGE OUTER "/.starry-home-v1.img"
#define DISK "/dev/mmcblk0p6"
#define FLAGS (MS_NODEV | MS_NOSUID | MS_NOATIME | MS_NOEXEC)

static int fail(const char *op)
{
    perror(op);
    return 1;
}

int main(void)
{
    unsigned char sb[1024];
    int disk = open(DISK, O_RDONLY);
    if (disk < 0 || pread(disk, sb, sizeof(sb), 1024) != sizeof(sb))
        return fail("Home: read eMMC");
    close(disk);
    // Check ext4 magic, clean state and absence of a pending journal replay.
    if (sb[56] != 0x53 || sb[57] != 0xef || sb[58] != 1 || (sb[96] & 4)) {
        fprintf(stderr, "Home: offline check required (state=%u flags=%u)\n", sb[58], sb[96]);
        return 1;
    }
    if (mount(DISK, OUTER, "ext4", FLAGS, NULL))
        return fail("Home: mount eMMC");
    struct stat st;
    int image = open(IMAGE, O_RDWR | O_NOFOLLOW);
    if (image < 0 || fstat(image, &st))
        return fail("Home: open image");
    if (!S_ISREG(st.st_mode) || st.st_uid || (st.st_mode & 077) ||
        st.st_nlink != 1 || st.st_size != 64 * 1024 * 1024 ||
        pread(image, sb, sizeof(sb), 1024) != sizeof(sb) ||
        memcmp(sb + 120, "STARRY_HOME", sizeof("STARRY_HOME"))) {
        fputs("Home: invalid image\n", stderr);
        return 1;
    }
    int loop = open("/dev/loop0", O_RDWR);
    if (loop < 0 || ioctl(loop, LOOP_SET_FD, image))
        return fail("Home: attach loop");
    if (mount("/dev/loop0", "/home", "ext4", FLAGS, NULL))
        return fail("Home: mount image");
    close(loop);
    close(image);
    char marker[16] = {0};
    int fd = open("/home/.starry-home", O_RDONLY | O_NOFOLLOW);
    if (fd < 0 || read(fd, marker, sizeof(marker)) != 15 ||
        strcmp(marker, "SE3588 home v1\n")) {
        fputs("Home: missing image marker\n", stderr);
        return 1;
    }
    close(fd);
    puts("Home: eMMC image mounted");
    return 0;
}
