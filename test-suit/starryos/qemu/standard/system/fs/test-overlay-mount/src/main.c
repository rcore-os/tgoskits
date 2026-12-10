#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <ftw.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/xattr.h>
#include <unistd.h>

#define FSOPEN_CLOEXEC 0x00000001
#define FSCONFIG_SET_FLAG 0
#define FSCONFIG_SET_STRING 1
#define FSCONFIG_CMD_CREATE 6
#define FSCONFIG_CMD_RECONFIGURE 7
#define FSMOUNT_CLOEXEC 0x00000001
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004

static void require(int condition, const char *operation)
{
    if (!condition) {
        fprintf(stderr, "FAIL: %s: %s\n", operation, strerror(errno));
        exit(1);
    }
}

static int remove_fixture_entry(const char *path, const struct stat *st, int type, struct FTW *ftw)
{
    (void)st;
    (void)type;
    (void)ftw;
    return remove(path);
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

static void check_xattr_copy_up(const char *base, const char *mountpoint, const char *lower_payload)
{
    char writable[128], work[128], options[512], copied[160], mounted_file[160];
    snprintf(writable, sizeof writable, "%s/writable", base);
    snprintf(work, sizeof work, "%s/work", base);
    snprintf(options, sizeof options, "lowerdir=%s/lo\\:wer\\,layer,upperdir=%s,workdir=%s",
            base, writable, work);
    snprintf(copied, sizeof copied, "%s/payload", writable);
    snprintf(mounted_file, sizeof mounted_file, "%s/payload", mountpoint);
    require(mkdir(writable, 0700) == 0 && mkdir(work, 0700) == 0,
            "create overlay upper and work directories");
    require(setxattr(lower_payload, "user.fixture", "lower", 5, XATTR_CREATE) == 0,
            "create lower file attribute");
    char lower_link[192], view_link[192];
    snprintf(lower_link, sizeof lower_link, "%s/lo:wer,layer/whiteout-reader", base);
    snprintf(view_link, sizeof view_link, "%s/whiteout-reader", mountpoint);
    require(link(lower_payload, lower_link) == 0, "create a lower hard link for whiteout");
    char first[192], second[192];
    snprintf(first, sizeof first, "%s/hard-a", writable);
    snprintf(second, sizeof second, "%s/hard-b", writable);
    int initial = open(first, O_CREAT | O_RDONLY, 0600);
    require(initial >= 0 && close(initial) == 0 && link(first, second) == 0,
            "create two upper names before overlay mount");
    require(mount("overlay", mountpoint, "overlay", 0, options) == 0,
            "mount writable overlay");

    int reader = open(view_link, O_RDONLY | O_CLOEXEC);
    require(reader >= 0, "open lower file through overlay before whiteout");
    require(unlink(view_link) == 0, "whiteout lower name");
    require(mount(NULL, mountpoint, NULL, MS_REMOUNT | MS_RDONLY, NULL) == -1 && errno == EBUSY,
            "whiteout leaves an open inode pending on the overlay");
    require(close(reader) == 0 &&
                mount(NULL, mountpoint, NULL, MS_REMOUNT | MS_RDONLY, NULL) == 0 &&
                mount(NULL, mountpoint, NULL, MS_REMOUNT, NULL) == 0,
            "releasing whiteouted file permits overlay remount");
    snprintf(first, sizeof first, "%s/hard-a", mountpoint);
    snprintf(second, sizeof second, "%s/hard-b", mountpoint);
    reader = open(first, O_RDONLY);
    require(reader >= 0 && unlink(first) == 0 &&
                mount(NULL, mountpoint, NULL, MS_REMOUNT | MS_RDONLY, NULL) == 0 &&
                mount(NULL, mountpoint, NULL, MS_REMOUNT, NULL) == 0,
            "remaining upper hard link allows a read-only remount");
    require(unlink(second) == 0 &&
                mount(NULL, mountpoint, NULL, MS_REMOUNT | MS_RDONLY, NULL) == -1 && errno == EBUSY,
            "last upper link belongs to the same open overlay inode");
    close(reader);
    char value[16];
    require(getxattr(mounted_file, "user.fixture", value, sizeof value) == 5 &&
                memcmp(value, "lower", 5) == 0,
            "read lower attribute through overlay");
    int fd = open(mounted_file, O_WRONLY | O_CLOEXEC);
    require(fd >= 0 && write(fd, "upper", 5) == 5, "copy up by writing file data");
    require(close(fd) == 0, "close copied file");
    require(getxattr(copied, "user.fixture", value, sizeof value) == 5 &&
                memcmp(value, "lower", 5) == 0,
            "regular copy-up preserves the lower attribute");

    require(setxattr(mounted_file, "user.fixture", "upper", 5, XATTR_REPLACE) == 0,
            "replace the visible upper attribute");
    require(getxattr(lower_payload, "user.fixture", value, sizeof value) == 5 &&
                memcmp(value, "lower", 5) == 0,
            "replacing an overlay attribute leaves the lower unchanged");
    require(removexattr(mounted_file, "user.fixture") == 0, "remove overlay attribute");
    require(getxattr(mounted_file, "user.fixture", value, sizeof value) == -1 &&
                errno == ENODATA,
            "removed attribute stays hidden by the upper inode");

    require(umount(mountpoint) == 0 && unlink(lower_link) == 0, "unmount writable overlay");
}

int main(void)
{
    char base[] = "/overlay-mount-XXXXXX";
    require(mkdtemp(base) != NULL, "create overlay test directory");

    char lower[128], lower_base[128], upper[128], payload[160], legacy[192];
    snprintf(lower, sizeof lower, "%s/lo:wer,layer", base);
    snprintf(lower_base, sizeof lower_base, "%s/base", base);
    snprintf(upper, sizeof upper, "%s/mount", base);
    snprintf(payload, sizeof payload, "%s/payload", lower);
    require(mkdir(lower, 0700) == 0 && mkdir(lower_base, 0700) == 0 && mkdir(upper, 0700) == 0,
            "create directories for lower layer and mount");
    int fd = open(payload, O_WRONLY | O_CREAT | O_EXCL, 0600);
    require(fd >= 0 && write(fd, "lower", 5) == 5, "write the lower-layer file");
    close(fd);

    snprintf(legacy, sizeof legacy, "lowerdir=%s/lo\\:wer\\,layer", base);
    require(mount("overlay", upper, "overlay", 0, legacy) == -1 && errno == EINVAL,
            "a read-only overlay requires at least two lower layers");
    snprintf(legacy, sizeof legacy, "lowerdir=%s/lo\\:wer\\,layer:%s/base", base, base);
    require(mount("overlay", upper, "overlay", 0, legacy) == 0,
            "legacy mount resolves colon and comma in escaped directory name");
    require(mount(NULL, upper, NULL, MS_REMOUNT, NULL) == -1 && errno == EROFS,
            "legacy remount cannot make a lower-only overlay writable");
    check_mount(upper);

    int fsfd = syscall(SYS_fsopen, "overlay", FSOPEN_CLOEXEC);
    require(fsfd >= 0, "fsopen overlay");
    require(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, "lowerdir+", lower, 0) == 0,
            "configure the modern lower layer using the literal path");
    require(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, "lowerdir+", lower_base, 0) == 0,
            "add the second lower layer to the read-only overlay");
    require(syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) == 0,
            "create overlay superblock");
    int mfd = syscall(SYS_fsmount, fsfd, FSMOUNT_CLOEXEC, 0);
    require(mfd >= 0, "fsmount overlay");
    require(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_FLAG, "rw", NULL, 0) == 0 &&
                syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_RECONFIGURE, NULL, NULL, 0) == -1 &&
                errno == EROFS,
            "reconfiguration cannot make a lower-only overlay writable");
    close(fsfd);
    require(syscall(SYS_move_mount, mfd, "", AT_FDCWD, upper,
                    MOVE_MOUNT_F_EMPTY_PATH) == 0,
            "attach detached overlay");
    close(mfd);
    check_mount(upper);

    check_xattr_copy_up(base, upper, payload);

    require(nftw(base, remove_fixture_entry, 16, FTW_DEPTH | FTW_PHYS) == 0,
            "remove overlay test files");
    puts("overlay mount APIs passed");
    return 0;
}
