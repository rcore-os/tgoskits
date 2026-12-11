#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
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
#define CONFIG_CREATE 6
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

static void check_delegated_options(void)
{
    int ctx = syscall(SYS_fsopen, "tmpfs", 0);
    check(ctx >= 0, "open a context for delegated option staging");
    if (ctx < 0)
        return;
    pid_t child = fork();
    if (!child) {
        if (setuid(65534) != 0)
            _exit(1);
        if (syscall(SYS_fsconfig, ctx, CONFIG_SET_FLAG, "rw", NULL, 0) < 0)
            _exit(2);
        if (syscall(SYS_fsconfig, ctx, CONFIG_CREATE, NULL, NULL, 0) != -1 || errno != EPERM)
            _exit(3);
        _exit(0);
    }
    int status = 0;
    check(child > 0 && waitpid(child, &status, 0) == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == 0, "context fd permits staging without granting create authority");
    check(syscall(SYS_fsconfig, ctx, CONFIG_CREATE, NULL, NULL, 0) == 0,
          "authorized creator can commit after a rejected create");
    close(ctx);
}

static int check_sysfs_netns(const char *target)
{
    struct stat initial, view, repeated;
    if (stat("/sys/devices", &initial) < 0)
        return 1;
    errno = 0;
    if (mount("sysfs", target, "sysfs", 0, NULL) != -1 || errno != EPERM)
        return 2;
    if (unshare(CLONE_NEWNET) < 0 || mount("sysfs", target, "sysfs", 0, NULL) < 0)
        return 3;
    int dir = open(target, O_RDONLY | O_DIRECTORY);
    if (dir < 0 || fstatat(dir, "devices", &view, 0) < 0 ||
        !S_ISDIR(view.st_mode) || view.st_dev == initial.st_dev)
        return 4;
    close(dir);
    if (mount(NULL, target, NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0 ||
        mount(NULL, target, NULL, MS_REMOUNT | MS_BIND, NULL) < 0)
        return 8;
    const char *again = "/tmp/sysfs-netns-repeat";
    if ((mkdir(again, 0700) < 0 && errno != EEXIST) ||
        mount("sysfs", again, "sysfs", 0, NULL) < 0)
        return 5;
    if (stat(again, &repeated) < 0 || repeated.st_dev != view.st_dev)
        return 6;
    if (umount(again) < 0 || rmdir(again) < 0 || umount(target) < 0)
        return 7;
    return 0;
}

/* Enter the user namespace only after preparing its inherited sysfs view. */
static int sysfs_inherited_view(const char *target, int masked)
{
    if (unshare(CLONE_NEWNS) < 0 || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0)
        return 1;
    if (masked) {
        if (mount("tmpfs", "/sys/devices", "tmpfs", 0, NULL) < 0)
            return 2;
    } else if (mount(NULL, "/sys", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) {
        return 3;
    }
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWNET) < 0)
        return 4;
    errno = 0;
    if (mount("sysfs", target, "sysfs", 0, NULL) != -1 || errno != EPERM)
        return 5;
    if (!masked) {
        if (mount("sysfs", target, "sysfs", MS_RDONLY, NULL) < 0)
            return 6;
        errno = 0;
        if (mount(NULL, target, NULL, MS_BIND | MS_REMOUNT, NULL) != -1 || errno != EPERM)
            return 7;
    }
    return 0;
}

static int check_userns_mounts(const char *target)
{
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0)
        return 1;
    if (check_sysfs_netns(target) != 0)
        return 30;
    int inherited = syscall(SYS_fspick, AT_FDCWD, target, 0);
    if (inherited < 0)
        return 2;
    if (syscall(SYS_fsconfig, inherited, CONFIG_RECONFIGURE, NULL, NULL, 0) != -1 ||
        errno != EPERM)
        return 3;
    close(inherited);
    if (mount("none", target, "tmpfs", 0, NULL) < 0)
        return 4;
    int owned = syscall(SYS_fspick, AT_FDCWD, target, 0);
    if (owned < 0 || syscall(SYS_fsconfig, owned, CONFIG_SET_FLAG, "ro", NULL, 0) < 0 ||
        syscall(SYS_fsconfig, owned, CONFIG_RECONFIGURE, NULL, NULL, 0) < 0)
        return 5;
    close(owned);
    return 0;
}

static void check_unlinked_reader(int root, const char *target)
{
    int victim = openat(root, "orphan", O_CREAT | O_RDONLY, 0600);
    check(victim >= 0, "open a read-only inode");
    if (victim < 0)
        return;
    check(linkat(root, "orphan", root, "remaining", 0) == 0 &&
          unlinkat(root, "orphan", 0) == 0 &&
          mount(NULL, target, NULL, MS_REMOUNT | MS_RDONLY, NULL) == 0 &&
          mount(NULL, target, NULL, MS_REMOUNT, NULL) == 0,
          "reader with a remaining hard link allows a read-only remount");
    int replacement = openat(root, "replacement", O_CREAT | O_RDONLY, 0600);
    check(replacement >= 0, "create replacement inode");
    if (replacement >= 0) {
        check(renameat(root, "replacement", root, "remaining") == 0 &&
              mount(NULL, target, NULL, MS_REMOUNT | MS_RDONLY, NULL) < 0 && errno == EBUSY,
              "renaming over the last link of an open inode prevents a read-only remount");
        close(victim);
        check(mount(NULL, target, NULL, MS_REMOUNT | MS_RDONLY, NULL) == 0 &&
              mount(NULL, target, NULL, MS_REMOUNT, NULL) == 0,
              "closing the removed inode permits remount with a linked reader still open");
        check(unlinkat(root, "remaining", 0) == 0 &&
              mount(NULL, target, NULL, MS_REMOUNT | MS_RDONLY, NULL) < 0 && errno == EBUSY,
              "unlinking a read-only descriptor's last name prevents a read-only remount");
        close(replacement);
    } else {
        close(victim);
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
        int writer = openat(root, "writer", O_CREAT | O_RDWR, 0600);
        check(writer >= 0, "hold an open writer on the picked filesystem");
        if (writer >= 0) {
            check(syscall(SYS_fsconfig, ctx, CONFIG_SET_FLAG, "ro", NULL, 0) == 0 &&
                  syscall(SYS_fsconfig, ctx, CONFIG_RECONFIGURE, NULL, NULL, 0) < 0 &&
                  errno == EBUSY,
                  "read-only reconfiguration with a live writer is rejected");
            check(write(writer, "x", 1) == 1 && mkdirat(root, "after-failure", 0700) == 0,
                  "failed reconfiguration preserves write access");
            check(syscall(SYS_fsconfig, ctx, CONFIG_SET_FLAG, "rw", NULL, 0) < 0 &&
                  errno == EBUSY, "failed fscontext rejects further configuration");
            check(ftruncate(writer, 4096) == 0, "size mapping fixture");
            void *mapping = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, writer, 0);
            close(writer);
            check(mapping != MAP_FAILED, "retain shared writable mapping after closing fd");
            if (mapping != MAP_FAILED) {
                check(mount(NULL, target, NULL, MS_REMOUNT | MS_RDONLY, NULL) == -1 &&
                      errno == EBUSY, "legacy remount observes mapping writer");
                check(munmap(mapping, 4096) == 0, "release last mapping writer");
            }
        }
        int sub = syscall(SYS_fspick, root, "subdir", 0);
        check(sub < 0 && errno == EINVAL, "fspick requires a mount root");
        if (sub >= 0)
            close(sub);
        close(ctx);
        check_unlinked_reader(root, target);
        ctx = syscall(SYS_fspick, AT_FDCWD, target, 0);
        check(ctx >= 0 && fcntl(ctx, F_GETFD) == 0 &&
              syscall(SYS_fsconfig, ctx, CONFIG_SET_FLAG, "ro", NULL, 0) == 0 &&
              syscall(SYS_fsconfig, ctx, CONFIG_RECONFIGURE, NULL, NULL, 0) == 0 &&
              mkdirat(root, "readonly", 0700) == -1 && errno == EROFS,
              "fresh context mounts read-only after all writers have closed");
        if (ctx >= 0) {
            check(syscall(SYS_fsconfig, ctx, CONFIG_SET_FLAG, "rw", NULL, 0) == 0 &&
                  syscall(SYS_fsconfig, ctx, CONFIG_RECONFIGURE, NULL, NULL, 0) == 0 &&
                  mkdirat(root, "writable", 0700) == 0,
                  "remount writable after a successful read-only transition");
            close(ctx);
        }
    }
    for (int masked = 0; masked <= 1; ++masked) {
        pid_t probe = fork();
        if (probe == 0)
            _exit(sysfs_inherited_view(target, masked));
        int status = 0;
        check(probe > 0 && waitpid(probe, &status, 0) == probe &&
              WIFEXITED(status) && WEXITSTATUS(status) == 0,
              masked ? "covered sysfs devices remain hidden in delegated mounts" :
                       "delegated sysfs respects inherited readonly state");
    }
    pid_t child = fork();
    if (!child)
        _exit(check_userns_mounts(target));
    int status = 0;
    check(child > 0 && waitpid(child, &status, 0) == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == 0, "child user namespace reconfigures only its own superblock");
    if (WIFEXITED(status) && WEXITSTATUS(status) != 0)
        printf("INFO: user namespace mount check failed at step %d\n", WEXITSTATUS(status));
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

    check_delegated_options();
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
