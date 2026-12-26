#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/kexec.h>
#include <linux/reboot.h>
#include <stdio.h>
#include <string.h>
#include <sys/reboot.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int receive(const char *expected)
{
    char token[33] = {0};
    int fd = open("/handoff-token", O_RDONLY);
    if (fd < 0)
        return 1;

    ssize_t length = read(fd, token, sizeof(token));
    close(fd);
    if (length != 32 || strcmp(token, expected) != 0)
        return 1;

    printf("STARRY_KEXEC_RECEIVER_OK pid=1 token=%s\n", token);
    return 0;
}

static long execute(void)
{
    return syscall(SYS_reboot, (long)LINUX_REBOOT_MAGIC1, (long)LINUX_REBOOT_MAGIC2,
                   (long)LINUX_REBOOT_CMD_KEXEC, 0L);
}

/* An unprivileged caller must be rejected before any image validation. */
static int check_unprivileged(void)
{
    pid_t child = fork();
    if (child < 0)
        return 1;
    if (child == 0) {
        if (setgid(1000) != 0 || setuid(1000) != 0)
            _exit(2);
        errno = 0;
        long result = syscall(SYS_kexec_file_load, -1L, -1L, 0UL, NULL, 0UL);
        _exit(result == -1 && errno == EPERM ? 0 : 3);
    }

    int status = 0;
    if (waitpid(child, &status, 0) != child)
        return 1;
    return WIFEXITED(status) && WEXITSTATUS(status) == 0 ? 0 : 1;
}

/* Without the opt-in boot argument the handoff must fail closed. */
static int probe_disabled(void)
{
    errno = 0;
    long result = syscall(SYS_kexec_file_load, -1L, -1L, 0UL, NULL, 0UL);
    printf("STARRY_KEXEC_PROBE_DISABLED errno=%d\n", errno);
    return result == -1 && errno == EOPNOTSUPP ? 0 : 1;
}

static int send(const char *token)
{
    int image = open("/next.Image", O_RDONLY);
    int initrd = open("/next.cpio", O_RDONLY);
    if (image < 0 || initrd < 0) {
        perror("open next kernel or initramfs");
        return 1;
    }

    char command_line[128];
    int length = snprintf(command_line, sizeof(command_line),
                          "rdinit=/init -- receiver %s", token);
    if (length < 0 || (size_t)length >= sizeof(command_line))
        return 1;

    printf("STARRY_KEXEC_SENDER_READY pid=1 token=%s\n", token);
    fflush(stdout);
    long result = syscall(SYS_kexec_file_load, (long)image, (long)initrd,
                          (size_t)length + 1, command_line, 0UL);
    int error = errno;
    if (result != 0) {
        printf("STARRY_KEXEC_LOAD_FAILED errno=%d\n", error);
        return 1;
    }
    if (check_unprivileged() != 0) {
        printf("STARRY_KEXEC_UNPRIVILEGED_FAILED\n");
        return 1;
    }

    // In the same VM, verify unload clears the executable image and a failed
    // replacement leaves the previously loaded image ready to boot.
    if (syscall(SYS_kexec_file_load, -1L, -1L, 0UL, NULL, (long)KEXEC_FILE_UNLOAD) != 0 ||
        execute() != -1 || errno != EINVAL ||
        syscall(SYS_kexec_file_load, (long)image, (long)initrd,
                (size_t)length + 1, command_line, 0UL) != 0 ||
        syscall(SYS_kexec_file_load, (long)initrd, (long)initrd,
                (size_t)length + 1, command_line, 0UL) != -1 || errno != ENOEXEC) {
        printf("STARRY_KEXEC_IMAGE_STATE_FAILED errno=%d\n", errno);
        return 1;
    }
    close(initrd);
    close(image);
    puts("STARRY_KEXEC_IMAGE_STATE_OK");
    printf("STARRY_KEXEC_EXECUTE token=%s\n", token);
    fflush(stdout);
    execute();
    printf("STARRY_KEXEC_EXECUTE_RETURNED errno=%d\n", errno);
    return 1;
}

int main(int argc, char **argv)
{
    int failed = 1;
    if (getpid() == 1 && argc == 3 && strlen(argv[2]) == 32) {
        if (strcmp(argv[1], "receiver") == 0)
            failed = receive(argv[2]);
        else if (strcmp(argv[1], "sender") == 0)
            failed = send(argv[2]);
        else if (strcmp(argv[1], "disabled") == 0)
            failed = probe_disabled();
    }
    if (failed)
        puts("STARRY_KEXEC_FIXTURE_FAILED");
    fflush(stdout);
    reboot(RB_POWER_OFF);
    return failed;
}
