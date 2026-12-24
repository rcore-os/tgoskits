#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#define LOOP_SET_FD 0x4C00
#define LOOP_CLR_FD 0x4C01
#define LOOP_CTL_GET_FREE 0x4C82

int main(void)
{
    struct stat metadata;
    char backing_path[] = "/tmp/loop-control-XXXXXX";
    char device[64];
    int control = -1, loop = -1, backing = -1, bound = 0;
    int failed = 1;
    const char *step = "identify loop-control device";
    if (stat("/dev/loop-control", &metadata) != 0 || !S_ISCHR(metadata.st_mode) ||
        major(metadata.st_rdev) != 10 || minor(metadata.st_rdev) != 237)
        goto out;

    step = "select an unbound loop";
    control = open("/dev/loop-control", O_RDONLY | O_CLOEXEC);
    int index = control < 0 ? -1 : ioctl(control, LOOP_CTL_GET_FREE, 0);
    if (index < 0)
        goto out;
    snprintf(device, sizeof(device), "/dev/loop%d", index);
    loop = open(device, O_RDWR | O_CLOEXEC);
    backing = mkstemp(backing_path);
    if (backing >= 0)
        unlink(backing_path);
    step = "bind the selected loop";
    if (loop < 0 || backing < 0 || ftruncate(backing, 4096) != 0 ||
        ioctl(loop, LOOP_SET_FD, backing) != 0)
        goto out;
    bound = 1;

    step = "skip the bound loop";
    int another = ioctl(control, LOOP_CTL_GET_FREE, 0);
    if (another < 0 || another == index)
        goto out;

    step = "make the released loop available";
    if (ioctl(loop, LOOP_CLR_FD, 0) != 0)
        goto out;
    bound = 0;
    close(loop);
    loop = -1;
    failed = ioctl(control, LOOP_CTL_GET_FREE, 0) != index;
out:
    if (bound)
        ioctl(loop, LOOP_CLR_FD, 0);
    if (backing >= 0)
        close(backing);
    if (loop >= 0)
        close(loop);
    if (control >= 0)
        close(control);
    if (failed) {
        fprintf(stderr, "FAIL: %s\n", step);
        return 1;
    }
    puts("PASS: loop-control tracks bind and release");
    return 0;
}
