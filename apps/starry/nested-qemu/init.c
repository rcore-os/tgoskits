#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/reboot.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

#if defined(__riscv) && __riscv_xlen == 64
#define INNER_MACHINE "riscv64"
#elif defined(__x86_64__)
#define INNER_MACHINE "x86_64"
#elif defined(__aarch64__)
#define INNER_MACHINE "aarch64"
#elif defined(__loongarch64)
#define INNER_MACHINE "loongarch64"
#else
#error "The nested init requires RISC-V64, x86_64, AArch64, or LoongArch64"
#endif

static int check_boot(int argc, char **argv)
{
    char data[64];
    struct utsname uts;
    if (getpid() != 1 || argc != 2 || uname(&uts) ||
        strcmp(uts.machine, INNER_MACHINE) || strlen(argv[1]) != 32)
        return 1;

    int fd = open("/boot-id", O_RDONLY);
    if (fd < 0 || read(fd, data, sizeof(data)) != 32 ||
        close(fd) || memcmp(data, argv[1], 32))
        return 2;

#ifdef NESTED_COMPARE
    int channel[2];
    if (pipe(channel))
        return 6;
#endif
    pid_t pid = fork();
    if (pid < 0)
        return 3;
    if (pid == 0) {
        int out = open("/tmp/inner-result", O_CREAT | O_EXCL | O_WRONLY, 0600);
        if (out < 0 || write(out, argv[1], 32) != 32 || close(out))
            _exit(1);
#ifdef NESTED_COMPARE
        if (close(channel[0]) || rename("/tmp/inner-result", "/tmp/renamed") ||
            write(channel[1], argv[1], 32) != 32 || close(channel[1]))
            _exit(2);
#endif
        _exit(42);
    }
    int status;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 42)
        return 4;
#ifdef NESTED_COMPARE
    if (close(channel[1]) || read(channel[0], data, sizeof(data)) != 32 ||
        close(channel[0]) || memcmp(data, argv[1], 32))
        return 7;
    const char *result = "/tmp/renamed";
#else
    const char *result = "/tmp/inner-result";
#endif
    fd = open(result, O_RDONLY);
    if (fd < 0 || read(fd, data, sizeof(data)) != 32 ||
        close(fd) || memcmp(data, argv[1], 32) || unlink(result))
        return 5;
    return 0;
}

int main(int argc, char **argv)
{
    puts("NESTED_INIT_STARTED");
    fflush(stdout);
    int rc = check_boot(argc, argv);
    if (rc)
        printf("NESTED_INIT_FAILED step=%d\n", rc);
    else
        printf("NESTED_INIT_OK arch=%s pid=1 child=42 boot=%s\n", INNER_MACHINE, argv[1]);
    fflush(stdout);
#if defined(__aarch64__) || defined(NESTED_COMPARE)
    /* Wait for serial output before poweroff can discard pending bytes. */
    if (tcdrain(STDOUT_FILENO) < 0)
        perror("NESTED_INIT_FAILED serial drain");
#endif
    reboot(RB_POWER_OFF);
    perror("NESTED_INIT_FAILED poweroff");
    return 1;
}
