#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/reboot.h>
#include <unistd.h>

int main(int argc, char **argv)
{
    static const char expected[] = "read from the second initramfs\n";
    char data[sizeof(expected)];
    int fd = open("/handoff-token", O_RDONLY);
    if (getpid() != 1 || argc != 2 || strcmp(argv[1], "linux-kexec") != 0 ||
        fd < 0 || read(fd, data, sizeof(data)) != sizeof(expected) - 1 ||
        memcmp(data, expected, sizeof(expected) - 1) != 0) {
        fprintf(stderr, "STARRY_LINUX_KEXEC_FAILED: pid=%ld argc=%d fd=%d\n",
                (long)getpid(), argc, fd);
        return 1;
    }
    if (close(fd) < 0)
        return 1;
    puts("STARRY_LINUX_KEXEC_PASSED");
    fflush(stdout);
    reboot(RB_POWER_OFF);
    perror("STARRY_LINUX_KEXEC_FAILED: poweroff returned");
    return 1;
}
