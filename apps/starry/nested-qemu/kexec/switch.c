// PID 1 in the nested RISC-V guest, never a host program.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#if !defined(__riscv) || __riscv_xlen != 64
#error "Requires the RISC-V64 StarryOS guest"
#endif

static int failed(const char *operation)
{
    fprintf(stderr, "NESTED_HANDOFF_FAILED %s: %s\n", operation, strerror(errno));
    return 1;
}

int main(int argc, char **argv)
{
    if (getpid() != 1 || argc != 2 || strlen(argv[1]) != 32) {
        fputs("NESTED_HANDOFF_FAILED init arguments\n", stderr);
        return 1;
    }
    const char *id = argv[1];
    struct stat st;
    if (stat("/boot/config", &st) == 0) {
        fputs("NESTED_HANDOFF_FAILED stale archive\n", stderr);
        return 1;
    }
    if (errno != ENOENT)
        return failed("stat /boot/config");
    char args[160];
    int n = snprintf(args, sizeof(args),
                     "root=/dev/nvme0n1 rw kexec init=/init -- %s", id);
    if (n < 0 || (size_t)n >= sizeof(args)) {
        fputs("NESTED_HANDOFF_FAILED command line\n", stderr);
        return 1;
    }
    int kernel = open("/next.elf", O_RDONLY);
    if (kernel < 0)
        return failed("open kernel");
    int archive = open("/proof.cpio", O_RDONLY);
    if (archive < 0)
        return failed("open archive");
    if (syscall(SYS_kexec_file_load, kernel, archive, (size_t)n + 1, args, 0UL) != 0)
        return failed("kexec_file_load");
    if (close(archive) || close(kernel))
        return failed("close image");
    sync();
    printf("NESTED_HANDOFF_LOADED boot=%s\n", id);
    fflush(stdout);
    // Linux reboot ABI: MAGIC1, MAGIC2, LINUX_REBOOT_CMD_KEXEC.
    if (syscall(SYS_reboot, 0xfee1deadUL, 672274793UL, 0x45584543UL, NULL) < 0)
        return failed("reboot KEXEC");
    fputs("NESTED_HANDOFF_FAILED reboot returned\n", stderr);
    return 1;
}
