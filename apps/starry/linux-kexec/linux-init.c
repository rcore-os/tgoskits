#define _GNU_SOURCE
#include <fcntl.h>
#include <linux/reboot.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <unistd.h>

static void fail(const char *operation)
{
    fprintf(stderr, "LINUX_KEXEC_FAILED: %s: %m\n", operation);
    exit(1);
}

int main(void)
{
    static const char cmdline[] = "console=" CONSOLE " rdinit=/init -- linux-kexec";
    if (getpid() != 1)
        return 1;
    int image = open("/starry.bin", O_RDONLY);
    if (image < 0)
        fail("open /starry.bin");
    int initrd = open("/starry.cpio", O_RDONLY);
    if (initrd < 0)
        fail("open /starry.cpio");
    if (syscall(SYS_kexec_file_load, image, initrd, sizeof(cmdline), cmdline, 0) != 0)
        fail("kexec_file_load");
    puts("LINUX_KEXEC_LOADED");
    fflush(stdout);
    syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
            LINUX_REBOOT_CMD_KEXEC, 0);
    fail("reboot(KEXEC) returned");
}
