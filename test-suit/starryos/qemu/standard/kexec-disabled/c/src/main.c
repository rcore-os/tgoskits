#define _GNU_SOURCE

#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_kexec_file_load
#define SYS_kexec_file_load 320
#endif

int main(void)
{
    errno = 0;
    long ret = syscall(SYS_kexec_file_load, -1, -1, 0, NULL, 0);
    if (ret == -1 && errno == ENOSYS) {
        printf("KEXEC_DISABLED_PASSED\n");
        return 0;
    }
    printf("KEXEC_DISABLED_FAILED ret=%ld errno=%d %s\n", ret, errno,
           strerror(errno));
    return 1;
}
