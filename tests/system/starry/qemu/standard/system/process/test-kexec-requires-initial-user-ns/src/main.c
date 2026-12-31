#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_kexec_file_load
#define SYS_kexec_file_load 294
#endif

#ifndef CLONE_NEWUSER
#define CLONE_NEWUSER 0x10000000
#endif

#define CAP_SYS_BOOT 22
#define KEXEC_LOAD 104
#define KEXEC_FILE_UNLOAD 0x1
#define KEXEC_FILE_ON_CRASH 0x2
#define KEXEC_FILE_UNKNOWN_FLAG 0x40
#define LINUX_REBOOT_MAGIC1 0xfee1dead
#define LINUX_REBOOT_MAGIC2 0x28121969
#define LINUX_REBOOT_CMD_KEXEC 0x45584543

static int passed;
static int failed;

#define CHECK(cond, msg) \
    do { \
        if (!(cond)) { \
            printf("  [FAIL] %s (errno=%d %s)\n", (msg), errno, strerror(errno)); \
            failed++; \
        } else { \
            printf("  [OK] %s\n", (msg)); \
            passed++; \
        } \
    } while (0)

static int write_file(const char *path, const char *content)
{
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    size_t len = strlen(content);
    ssize_t written = write(fd, content, len);
    int saved = errno;
    close(fd);
    errno = saved;
    return written == (ssize_t)len ? 0 : -1;
}

static int effective_cap(int cap)
{
    FILE *file = fopen("/proc/self/status", "r");
    if (file == NULL)
        return -1;

    char line[256];
    int found = 0;
    while (fgets(line, sizeof(line), file) != NULL) {
        if (strncmp(line, "CapEff:", 7) != 0)
            continue;
        unsigned long long bits = strtoull(line + 7, NULL, 16);
        found = (int)((bits >> cap) & 1);
        break;
    }
    fclose(file);
    return found;
}

static long kexec_file_load(long flags)
{
    errno = 0;
    return syscall(SYS_kexec_file_load, -1, -1, 0, NULL, flags);
}

int main(void)
{
    printf("[TEST] kexec_file_load requires the initial user namespace\n");

    CHECK(getuid() == 0, "runs as root in the initial user namespace");

    errno = 0;
    CHECK(syscall(KEXEC_LOAD, 0, 0, NULL, 0x100) == -1 && errno == EINVAL,
          "initial user namespace kexec_load reaches flag validation");

    errno = 0;
    CHECK(syscall(KEXEC_LOAD, 0, 0, NULL, 0) == 0,
          "initial user namespace kexec_load empty unload succeeds");

    long ret = kexec_file_load(KEXEC_FILE_UNKNOWN_FLAG);
    CHECK(ret == -1 && errno == EINVAL,
          "initial user namespace reaches flag validation before fd lookup");

    ret = kexec_file_load(KEXEC_FILE_ON_CRASH);
    CHECK(ret == -1 && errno == EOPNOTSUPP,
          "crash-image loading is unsupported");

    ret = kexec_file_load(KEXEC_FILE_UNLOAD | KEXEC_FILE_ON_CRASH);
    CHECK(ret == -1 && errno == EOPNOTSUPP,
          "unsupported flags are rejected before unload");

    ret = kexec_file_load(KEXEC_FILE_UNLOAD);
    CHECK(ret == 0, "an empty image slot can be unloaded");

    ret = kexec_file_load(0);
    CHECK(ret == -1 && (errno == EBADF || errno == EOPNOTSUPP),
          "initial user namespace passes the permission gate");

    CHECK(unshare(CLONE_NEWUSER) == 0, "create a child user namespace");
    CHECK(write_file("/proc/self/uid_map", "0 0 1") == 0,
          "map uid 0 inside the child user namespace");
    CHECK(effective_cap(CAP_SYS_BOOT) == 1,
          "CAP_SYS_BOOT remains effective in the child user namespace");

    ret = kexec_file_load(KEXEC_FILE_UNKNOWN_FLAG);
    CHECK(ret == -1 && errno == EPERM,
          "child user namespace is rejected before flag validation");

    ret = kexec_file_load(0);
    CHECK(ret == -1 && errno == EPERM,
          "child user namespace is rejected before fd lookup");

    errno = 0;
    ret = syscall(KEXEC_LOAD, 0, 0, NULL, 0x100);
    CHECK(ret == -1 && errno == EPERM,
          "child user namespace kexec_load is rejected before flag validation");

    CHECK(unshare(CLONE_NEWPID) == 0, "create a PID namespace owned by the child user namespace");
    pid_t pid = fork();
    CHECK(pid >= 0, "fork the initial process of the owned PID namespace");
    if (pid == 0) {
        errno = 0;
        long reboot_ret = syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
                                  LINUX_REBOOT_CMD_KEXEC);
        _exit(reboot_ret == -1 && errno == EINVAL ? 0 : 1);
    }
    if (pid > 0) {
        int status = 0;
        CHECK(waitpid(pid, &status, 0) == pid, "wait for the owned PID namespace child");
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "owned child PID namespace passes capability but rejects non-initial reboot");
    }

    printf("RESULT: %d passed, %d failed\n", passed, failed);
    return failed == 0 ? 0 : 1;
}
