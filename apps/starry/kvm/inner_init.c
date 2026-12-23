#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/reboot.h>
#include <sys/stat.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

#if !defined(__x86_64__)
#error "inner_init must be compiled for x86_64"
#endif

static int verify_inner_kernel(int argc, char **argv)
{
    struct utsname uts;
    if (getpid() != 1)
        return 1;
    if (uname(&uts) != 0 || strcmp(uts.machine, "x86_64") != 0)
        return 2;

    const char *token = (argc >= 2 && argv[1][0] != '\0') ? argv[1] : "default-token";
    size_t token_len = strlen(token);
    if (token_len == 0 || token_len > 64)
        return 3;

    mkdir("/tmp", 0755);

    pid_t pid = fork();
    if (pid < 0)
        return 4;
    if (pid == 0) {
        int out = open("/tmp/inner-verify", O_CREAT | O_TRUNC | O_WRONLY, 0600);
        if (out < 0)
            _exit(11);
        ssize_t written = write(out, token, token_len);
        if (written != (ssize_t)token_len || close(out) != 0)
            _exit(12);
        _exit(42);
    }

    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status) != 42)
        return 5;

    char buf[80];
    memset(buf, 0, sizeof(buf));
    int fd = open("/tmp/inner-verify", O_RDONLY);
    if (fd < 0)
        return 6;
    ssize_t got = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    unlink("/tmp/inner-verify");
    if (got != (ssize_t)token_len || memcmp(buf, token, token_len) != 0)
        return 7;

    printf("INNER_STARRY_INIT_OK arch=%s sysname=%s release=%s pid=1 child=42 token=%s\n",
           uts.machine, uts.sysname, uts.release, token);
    return 0;
}

int main(int argc, char **argv)
{
    puts("INNER_STARRY_INIT_START");
    fflush(stdout);
    int rc = verify_inner_kernel(argc, argv);
    if (rc != 0) {
        printf("INNER_STARRY_INIT_FAILED step=%d\n", rc);
    }
    fflush(stdout);
    /* Allow QEMU's 115200-baud 16550A virtual UART timer to drain the >16-byte TX line
     * before ACPI PM1a_CNT_BLK poweroff terminates the QEMU process under hardware KVM. */
    usleep(100000);
    reboot(RB_POWER_OFF);
    perror("INNER_STARRY_INIT_FAILED poweroff");
    return 1;
}
