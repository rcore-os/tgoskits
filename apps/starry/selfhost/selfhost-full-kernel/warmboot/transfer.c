#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/reboot.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#define FILE_UNLOAD 1UL
#define FILE_ON_CRASH 2UL
#define FILE_NO_INITRAMFS 4UL
#define REBOOT_KEXEC 0x45584543U
static long enter_loaded(void)
{
    return syscall(SYS_reboot, 0xfee1deadU, 0x28121969U, REBOOT_KEXEC, 0UL);
}
#if !defined(__x86_64__) || SYS_kexec_file_load != 320
#error needs x86_64 kexec_file_load
#endif
static void fail(const char *step)
{
    printf("WARM_FAILED stage=%s errno=%d\n", step, errno);
    fflush(stdout);
    sync();
    reboot(RB_POWER_OFF);
    _exit(2);
}
int main(int argc, char **argv)
{
    if (getpid() != 1 || argc != 4 || access("/opt/boot-id", F_OK) != 0)
        return 100;
    setbuf(stdout, NULL);
    char identity[33];
    int fd = open("/opt/boot-id", O_RDONLY);
    if (fd < 0 || read(fd, identity, sizeof(identity)) != 32 || close(fd) ||
        strlen(argv[3]) != 32 || memcmp(identity, argv[3], 32))
        fail("boot-id");
    char args[128];
    size_t len =
        snprintf(args, sizeof(args), "console=ttyS0 rdinit=/init -- %s", argv[3]) + 1;
    int kernel = open(argv[1], O_RDONLY), init = open(argv[2], O_RDONLY);
    if (kernel < 0 || init < 0 || len > sizeof(args))
        fail("open");
    printf("WARM_LOAD_BEGIN pid=%d kernel=%s initramfs=%s ticket=%s\n", getpid(), argv[1],
           argv[2], argv[3]);
    if (enter_loaded() != -1 || errno != EINVAL)
        fail("empty");
    if (syscall(SYS_reboot, 0U, 0U, REBOOT_KEXEC, 0UL) != -1 || errno != EINVAL)
        fail("magic");
    if (syscall(SYS_kexec_file_load, -1, -1, 0, NULL, 0x80000000UL) != -1 || errno != EINVAL)
        fail("unknown flag");
    if (syscall(SYS_kexec_file_load, -1, -1, 0, NULL, FILE_ON_CRASH) != -1 ||
        errno != EOPNOTSUPP)
        fail("unsupported crash");
    if (syscall(SYS_kexec_file_load, -1, -1, 0, NULL, 0UL) != -1 || errno != EBADF)
        fail("bad fd");
    puts("CHECK_ARGS empty=EINVAL unknown=EINVAL crash=EOPNOTSUPP badfd=EBADF");
    if (syscall(SYS_kexec_file_load, kernel, -1, len, args, FILE_NO_INITRAMFS) != 0)
        fail("no initrd");
    if (syscall(SYS_kexec_file_load, -1, -1, 0, NULL, FILE_UNLOAD) != 0)
        fail("unload");
    if (enter_loaded() != -1 || errno != EINVAL)
        fail("unloaded");
    puts("CHECK_UNLOAD ok");
    if (syscall(SYS_kexec_file_load, kernel, init, len, args, 0UL) != 0)
        fail("kexec_file_load");
    if (syscall(SYS_kexec_file_load, init, init, len, args, 0UL) != -1 || errno != ENOEXEC)
        fail("replace");
    if (lseek(kernel, 0, SEEK_CUR) != 0 || lseek(init, 0, SEEK_CUR) != 0)
        fail("offset");
    puts("CHECK_REPLACEMENT rejected=ENOEXEC offsets=0");
    int hold[2], status;
    if (pipe(hold))
        fail("pipe");
    pid_t pid = fork();
    if (pid < 0)
        fail("fork");
    if (!pid) {
        char c;
        close(hold[1]);
        _exit(read(hold[0], &c, 1) == 0 ? 42 : 1);
    }
    close(hold[0]);
    if (enter_loaded() != -1 || errno != EBUSY)
        fail("other task");
    close(hold[1]);
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status) != 42)
        fail("wait");
    puts("CHECK_BUSY rejected=EBUSY drained=42");
    if (close(kernel) || close(init))
        fail("close");
    memset(args, 0, sizeof(args));
    sync();
    puts("WARM_LOADED fds=closed sync=done");
    puts("WARM_HANDOFF request=reboot(KEXEC)");
    enter_loaded();
    fail("reboot");
}
