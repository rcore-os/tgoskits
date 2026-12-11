/* Loads a StarryOS kexec image and switches to it; never returns on success. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_kexec_file_load
#error "SYS_kexec_file_load is unavailable on this architecture"
#endif

#define KEXEC_FILE_NO_INITRAMFS 0x4
#define LINUX_REBOOT_MAGIC1 0xfee1deadUL
#define LINUX_REBOOT_MAGIC2 672274793
#define LINUX_REBOOT_CMD_KEXEC 0x45584543

int main(int argc, char **argv)
{
    if (argc != 3) {
        fprintf(stderr, "usage: kexec-switch <elf> <cmdline>\n");
        return 2;
    }
    int fd = open(argv[1], O_RDONLY);
    if (fd < 0) {
        perror("open image");
        return 1;
    }
    long rc = syscall(SYS_kexec_file_load, fd, -1L, (unsigned long)strlen(argv[2]) + 1,
                      argv[2], (unsigned long)KEXEC_FILE_NO_INITRAMFS);
    if (rc != 0) {
        fprintf(stderr, "SELFBUILD_KEXEC_FAILED: kexec_file_load errno=%d\n", errno);
        return 1;
    }
    close(fd);
    fflush(stdout);
    fsync(1);
    syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, LINUX_REBOOT_CMD_KEXEC, NULL);
    fprintf(stderr, "SELFBUILD_KEXEC_FAILED: reboot returned errno=%d\n", errno);
    return 1;
}
