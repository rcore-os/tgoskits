#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_open_tree
#define SYS_open_tree 428
#endif
#ifndef SYS_fsopen
#define SYS_fsopen 430
#endif
#ifndef SYS_fspick
#define SYS_fspick 433
#endif

#ifndef SYS_fsconfig
#define SYS_fsconfig 431
#endif
#define PICK_CLOEXEC 1
#define PICK_EMPTY_PATH 8
#define CONFIG_SET_FLAG 0
#define CONFIG_RECONFIGURE 7

static int passed;
static int failed;

static void check(int condition, const char *message)
{
    if (condition) {
        ++passed;
        printf("PASS: %s\n", message);
    } else {
        ++failed;
        printf("FAIL: %s\n", message);
    }
}

static void check_fspick(void)
{
    char target[] = "/tmp/fspick-XXXXXX";
    if (mkdtemp(target) == NULL) {
        check(0, "create fspick mountpoint");
        return;
    }
    if (mount("none", target, "tmpfs", 0, NULL) < 0) {
        check(0, "mount tmpfs for reconfiguration");
        rmdir(target);
        return;
    }
    int root = open(target, O_DIRECTORY | O_PATH);
    int ctx = syscall(SYS_fspick, root, "", PICK_EMPTY_PATH | PICK_CLOEXEC);
    check(ctx >= 0, "fspick selects the mounted filesystem by descriptor");
    if (ctx >= 0) {
        check(fcntl(ctx, F_GETFD) == FD_CLOEXEC, "fspick honors close-on-exec");
        check(syscall(SYS_fsconfig, ctx, CONFIG_SET_FLAG, "rw", NULL, 0) == 0 &&
              syscall(SYS_fsconfig, ctx, CONFIG_RECONFIGURE, NULL, NULL, 0) == 0 &&
              mkdirat(root, "subdir", 0700) == 0,
              "reconfigure an existing writable filesystem");
        int writer = openat(root, "writer", O_CREAT | O_WRONLY, 0600);
        check(writer >= 0, "hold an open writer on the picked filesystem");
        if (writer >= 0) {
            check(syscall(SYS_fsconfig, ctx, CONFIG_SET_FLAG, "ro", NULL, 0) == 0 &&
                  syscall(SYS_fsconfig, ctx, CONFIG_RECONFIGURE, NULL, NULL, 0) < 0 &&
                  (errno == EBUSY || errno == EOPNOTSUPP),
                  "read-only reconfiguration with a live writer is rejected");
            check(write(writer, "x", 1) == 1 && mkdirat(root, "after-failure", 0700) == 0,
                  "failed reconfiguration preserves write access");
            check(syscall(SYS_fsconfig, ctx, CONFIG_SET_FLAG, "rw", NULL, 0) < 0 &&
                  errno == EBUSY, "failed fscontext rejects further configuration");
            close(writer);
        }
        int sub = syscall(SYS_fspick, root, "subdir", 0);
        check(sub < 0 && errno == EINVAL, "fspick requires a mount root");
        if (sub >= 0)
            close(sub);
        close(ctx);
        ctx = syscall(SYS_fspick, AT_FDCWD, target, 0);
        check(ctx >= 0 && fcntl(ctx, F_GETFD) == 0 &&
              syscall(SYS_fsconfig, ctx, CONFIG_RECONFIGURE, NULL, NULL, 0) == 0,
              "picking the path again creates an independent context");
        if (ctx >= 0)
            close(ctx);
    }
    if (root >= 0)
        close(root);
    check(umount(target) == 0 && rmdir(target) == 0, "release picked filesystem");
}

static void expect_supported_fsopen(long ret, int saved_errno)
{
    check(ret >= 0, "fsopen supports the bounded tmpfs filesystem context");
    if (ret >= 0) {
        close((int)ret);
    } else {
        printf("INFO: fsopen errno: %s\n", strerror(saved_errno));
    }
}

int main(void)
{
    long ret;

    errno = 0;
    ret = syscall(SYS_fsopen, "tmpfs", 0);
    expect_supported_fsopen(ret, errno);

    check_fspick();

    errno = 0;
    ret = syscall(SYS_open_tree, AT_FDCWD, "/", O_CLOEXEC);
    check(ret >= 0, "open_tree returns a path descriptor");
    if (ret >= 0) {
        struct stat root = {0}, opened = {0};
        int fd = (int)ret;
        int fd_flags = fcntl(fd, F_GETFD);
        check(fd_flags >= 0 && (fd_flags & FD_CLOEXEC),
              "open_tree honors OPEN_TREE_CLOEXEC");
        check(stat("/", &root) == 0 && fstat(fd, &opened) == 0 &&
              S_ISDIR(opened.st_mode) && root.st_dev == opened.st_dev &&
              root.st_ino == opened.st_ino,
              "the path descriptor refers to the selected root");
        close(fd);
    } else {
        printf("INFO: open_tree errno: %s\n", strerror(errno));
    }

    printf("RESULT: %d passed / %d failed\n", passed, failed);
    if (failed == 0) {
        printf("TEST PASSED\n");
        return 0;
    }
    return 1;
}
