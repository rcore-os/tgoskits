#define _GNU_SOURCE
#include "test_framework.h"

#include <limits.h>
#include <sys/mount.h>

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <unistd.h>

#ifndef SYS_move_mount
#define SYS_move_mount 429
#endif
#ifndef SYS_fsopen
#define SYS_fsopen 430
#endif
#ifndef SYS_fsconfig
#define SYS_fsconfig 431
#endif
#ifndef SYS_fsmount
#define SYS_fsmount 432
#endif

#define FSOPEN_CLOEXEC 0x00000001
#define FSMOUNT_CLOEXEC 0x00000001
#define FSCONFIG_SET_FLAG 0
#define FSCONFIG_SET_STRING 1
#define FSCONFIG_CMD_CREATE 6
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004

#define DEVPTS_SUPER_MAGIC 0x1cd1
static char mount_path[PATH_MAX];

static int failures;

static void check(int condition, const char *message)
{
    if (condition) {
        printf("PASS: %s\n", message);
        return;
    }

    fprintf(stderr, "FAIL: %s: errno=%d (%s)\n", message, errno,
            strerror(errno));
    failures++;
}

static void set_string_option(int fsfd, const char *key, const char *value,
                              const char *message)
{
    errno = 0;
    check(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, key, value, 0) == 0,
          message);
}

static void verify_devpts_mount(void)
{
    struct statfs filesystem;
    struct stat metadata;

    errno = 0;
    int result = statfs(mount_path, &filesystem);
    check(result == 0, "statfs reports the attached devpts mount");
    if (result == 0) {
        check((unsigned long)filesystem.f_type == DEVPTS_SUPER_MAGIC,
              "statfs exposes the devpts filesystem identity");
    }

    char ptmx[sizeof(mount_path) + sizeof("/ptmx")];
    snprintf(ptmx, sizeof(ptmx), "%s/ptmx", mount_path);
    errno = 0;
    result = stat(ptmx, &metadata);
    check(result == 0, "devpts exposes its ptmx node");
    if (result == 0) {
        check((metadata.st_mode & 07777) == 0666,
              "ptmxmode applies through the new mount API");
    }

    int master = open(ptmx, O_RDWR | O_NOCTTY);
    check(master >= 0, "open allocates a PTY through the new devpts instance");
    if (master < 0) {
        return;
    }

    unsigned int number = ~0U;
    errno = 0;
    int numbered = ioctl(master, TIOCGPTN, &number) == 0;
    check(numbered,
          "TIOCGPTN reports the allocated PTY number");

    if (!numbered)
        goto close_master;
    char slave_path[sizeof(mount_path) + 16];
    int length =
        snprintf(slave_path, sizeof(slave_path), "%s/%u", mount_path, number);
    check(length > 0 && (size_t)length < sizeof(slave_path),
          "format the allocated slave path");
    if (length > 0 && (size_t)length < sizeof(slave_path)) {
        errno = 0;
        result = stat(slave_path, &metadata);
        check(result == 0, "the allocated slave appears in the new instance");
        if (result == 0) {
            check((metadata.st_mode & 07777) == 0620,
                  "mode applies through the new mount API");
            check(metadata.st_gid == 5,
                  "gid applies through the new mount API");
        }
    }
close_master:
    CHECK_CLEANUP(close(master) == 0, "close devpts PTY master");
}

int main(void)
{
    TEST_START("devpts-new-mount-api");
    int mounted = 0;
    if (test_workspace_path(mount_path, sizeof(mount_path), "devpts") != 0 ||
        mkdir(mount_path, 0755) != 0) {
        check(0, "create the devpts mountpoint");
        goto done;
    }

    errno = 0;
    int fsfd = syscall(SYS_fsopen, "devpts", FSOPEN_CLOEXEC);
    check(fsfd >= 0, "fsopen creates a devpts filesystem context");
    if (fsfd >= 0) {
        set_string_option(fsfd, "source", "devpts",
                          "fsconfig records the devpts mount source");
        set_string_option(fsfd, "mode", "0620",
                          "fsconfig accepts the devpts slave mode");
        set_string_option(fsfd, "gid", "5",
                          "fsconfig accepts the devpts slave gid");
        set_string_option(fsfd, "ptmxmode", "0666",
                          "fsconfig accepts the devpts ptmx mode");

        errno = 0;
        check(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_FLAG, "newinstance",
                      NULL, 0) == 0,
              "fsconfig accepts the devpts newinstance flag");

        if (failures == 0) {
            errno = 0;
            check(syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) == 0,
                  "fsconfig creates the configured devpts instance");
        }

        int mountfd = -1;
        if (failures == 0) {
            errno = 0;
            mountfd = syscall(SYS_fsmount, fsfd, FSMOUNT_CLOEXEC, 0);
            check(mountfd >= 0, "fsmount creates a detached devpts mount");
        }
        if (mountfd >= 0) {
            errno = 0;
            mounted = syscall(SYS_move_mount, mountfd, "", AT_FDCWD, mount_path,
                              MOVE_MOUNT_F_EMPTY_PATH) == 0;
            check(mounted, "move_mount attaches the devpts mount");
            if (mounted)
                verify_devpts_mount();
            CHECK_CLEANUP(close(mountfd) == 0, "close devpts mount fd");
        }
        CHECK_CLEANUP(close(fsfd) == 0, "close devpts filesystem context");
    }

    if (mounted)
        CHECK_CLEANUP(umount(mount_path) == 0, "unmount the owned devpts instance");
    CHECK_CLEANUP(rmdir(mount_path) == 0, "remove the private devpts mountpoint");
done:
    if (failures != 0 || __cleanup_failure != 0) {
        fprintf(stderr, "STARRY_DEVPTS_NEW_MOUNT_API_FAILED: %d checks\n",
                failures);
        return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : STARRY_TEST_STATUS_FAIL;
    }

    puts("STARRY_DEVPTS_NEW_MOUNT_API_PASSED");
    return 0;
}
