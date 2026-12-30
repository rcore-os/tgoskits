#define _GNU_SOURCE

#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_kexec_file_load
#define SYS_kexec_file_load 320
#endif

static int expect_error(const char *name, long ret, int expected)
{
    if (ret == -1 && errno == expected)
        return 0;
    printf("KEXEC_DISABLED_FAILED %s ret=%ld errno=%d %s\n", name, ret, errno,
           strerror(errno));
    return 1;
}

int main(void)
{
    int failed = expect_error("kexec_file_load",
                              syscall(SYS_kexec_file_load, -1, -1, 0, NULL, 0),
                              ENOSYS);
    failed |= expect_error("kexec_load", syscall(SYS_kexec_load, 0, 0, 0, 0),
                           ENOSYS);
    failed |= expect_error("reboot(KEXEC)",
                           syscall(SYS_reboot, 0xfee1deadU, 0x28121969U,
                                   0x45584543U, 0),
                           EINVAL);
    if (failed)
        return 1;
    puts("KEXEC_DISABLED_PASSED");
    return 0;
}
