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

#define FSOPEN_CLOEXEC 0x00000001
#define FSCONFIG_SET_STRING 1
#define FSCONFIG_CMD_CREATE 6
#define FSMOUNT_CLOEXEC 0x00000001
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004

static void require(int condition, const char *operation)
{
    if (!condition) {
        fprintf(stderr, "FAIL: %s: %s\n", operation, strerror(errno));
        exit(1);
    }
}

static void check_mount(const char *path)
{
    int dir = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    require(dir >= 0, "open overlay root");
    int fd = openat(dir, "payload", O_RDONLY | O_CLOEXEC);
    require(fd >= 0, "open lower-layer file through overlay");
    char buffer[8];
    require(read(fd, buffer, sizeof buffer) == 5 && memcmp(buffer, "lower", 5) == 0,
            "read lower-layer contents");
    close(fd);
    require(openat(dir, "payload", O_WRONLY) == -1 && errno == EROFS,
            "lower-only overlay rejects writes");
    close(dir);
    require(umount(path) == 0, "unmount overlay");
}

int main(void)
{
    char base[] = "/tmp/overlay-mount-XXXXXX";
    require(mkdtemp(base) != NULL, "create overlay test directory");

    char lower[128], upper[128], payload[160], legacy[192];
    snprintf(lower, sizeof lower, "%s/lo:wer,layer", base);
    snprintf(upper, sizeof upper, "%s/mount", base);
    snprintf(payload, sizeof payload, "%s/payload", lower);
    snprintf(legacy, sizeof legacy, "lowerdir=%s/lo\\:wer\\,layer", base);
    require(mkdir(lower, 0700) == 0 && mkdir(upper, 0700) == 0,
            "create directories for lower layer and mount");
    int fd = open(payload, O_WRONLY | O_CREAT | O_EXCL, 0600);
    require(fd >= 0 && write(fd, "lower", 5) == 5, "write the lower-layer file");
    close(fd);

    require(mount("overlay", upper, "overlay", 0, legacy) == 0,
            "legacy mount resolves colon and comma in escaped directory name");
    check_mount(upper);

    int fsfd = syscall(SYS_fsopen, "overlay", FSOPEN_CLOEXEC);
    require(fsfd >= 0, "fsopen overlay");
    require(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, "lowerdir+", lower, 0) == 0,
            "configure the modern lower layer using the literal path");
    require(syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) == 0,
            "create overlay superblock");
    int mfd = syscall(SYS_fsmount, fsfd, FSMOUNT_CLOEXEC, 0);
    require(mfd >= 0, "fsmount overlay");
    close(fsfd);
    require(syscall(SYS_move_mount, mfd, "", AT_FDCWD, upper,
                    MOVE_MOUNT_F_EMPTY_PATH) == 0,
            "attach detached overlay");
    close(mfd);
    check_mount(upper);

    require(unlink(payload) == 0 && rmdir(lower) == 0 &&
                rmdir(upper) == 0 && rmdir(base) == 0,
            "remove overlay test files");
    puts("overlay mount APIs passed");
    return 0;
}
