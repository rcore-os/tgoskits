#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

int main(void)
{
    int fd = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    if (fd >= 0) {
        close(fd);
        fputs("/dev/kvm unexpectedly present without VMX or SVM\n", stderr);
        return 1;
    }
    if (errno != ENOENT) {
        perror("open /dev/kvm");
        return 1;
    }
    puts("KVM_NO_VMX_PASSED");
    return 0;
}
