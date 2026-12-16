#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#define FSOPEN_CLOEXEC 0x00000001
#define FSCONFIG_SET_STRING 1
#define FSCONFIG_CMD_CREATE 6
#define FSMOUNT_CLOEXEC 0x00000001
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004

static int timespec_gt(struct timespec a, struct timespec b)
{
    return a.tv_sec > b.tv_sec || (a.tv_sec == b.tv_sec && a.tv_nsec > b.tv_nsec);
}

static void require(int condition, const char *operation)
{
    if (!condition) {
        fprintf(stderr, "FAIL: %s: %s\n", operation, strerror(errno));
        exit(1);
    }
}

static void advance_realtime_clock(long delta_sec)
{
    struct timespec now;
    require(syscall(SYS_clock_gettime, CLOCK_REALTIME, &now) == 0, "clock_gettime");
    now.tv_sec += delta_sec;
    require(syscall(SYS_clock_settime, CLOCK_REALTIME, &now) == 0, "clock_settime");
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
    require(mount("overlay", mountpoint, "overlay", 0, options) == 0,
            "mount writable overlay");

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

    require(umount(mountpoint) == 0, "unmount writable overlay");
    require(unlink(copied) == 0 && rmdir(writable) == 0 && rmdir(work) == 0,
            "remove overlay upper and work files");
}

static void check_nested_copy_up(const char *base, const char *mountpoint, const char *lower)
{
    char upper[128], work[128], options[512];
    snprintf(upper, sizeof upper, "%s/nested-upper", base);
    snprintf(work, sizeof work, "%s/nested-work", base);
    snprintf(options, sizeof options, "lowerdir=%s/lo\\:wer\\,layer,upperdir=%s,workdir=%s",
            base, upper, work);
    require(mkdir(upper, 0700) == 0 && mkdir(work, 0700) == 0,
            "create nested copy-up upper and work directories");
    int lower_dir = open(lower, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    require(lower_dir >= 0, "open native lower directory");
    require(mkdirat(lower_dir, "sub", 0755) == 0, "create lower-only directory");

    require(mount("overlay", mountpoint, "overlay", 0, options) == 0,
            "mount overlay with a lower-only child directory");
    int merged = open(mountpoint, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    require(merged >= 0, "open merged root");
    int held = openat(merged, "sub", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    require(held >= 0, "open lower-only child through overlay");
    struct stat before, after;
    require(fstat(held, &before) == 0, "stat held lower-only directory");
    require(fchmod(held, 0700) == 0, "copy up the held directory on chmod");
    require(fstat(held, &after) == 0 && after.st_ino == before.st_ino &&
                (after.st_mode & 0777) == 0700,
            "the held directory keeps its inode and uses the updated upper mode");

    int upper_dir = open(upper, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    require(upper_dir >= 0, "open native upper directory");
    require(fstatat(upper_dir, "sub", &after, 0) == 0 && (after.st_mode & 0777) == 0700,
            "chmod materializes and changes the native upper");
    require(fstatat(lower_dir, "sub", &after, 0) == 0 && (after.st_mode & 0777) == 0755,
            "copy-up does not change the native lower");
    close(held);
    close(merged);
    require(umount(mountpoint) == 0, "unmount nested copy-up overlay");
    require(unlinkat(upper_dir, "sub", AT_REMOVEDIR) == 0 &&
                unlinkat(lower_dir, "sub", AT_REMOVEDIR) == 0,
            "remove nested copy-up directories");
    close(upper_dir);
    close(lower_dir);
    require(rmdir(upper) == 0 && rmdir(work) == 0, "remove nested upper and work");
}

static void check_partial_whiteout_effects(const char *base, const char *mountpoint,
                                           const char *lower)
{
    char quota[128], upper[160], work[160], options[512];
    snprintf(quota, sizeof quota, "%s/quota", base);
    snprintf(upper, sizeof upper, "%s/upper", quota);
    snprintf(work, sizeof work, "%s/work", quota);
    snprintf(options, sizeof options, "lowerdir=%s/lo\\:wer\\,layer,upperdir=%s,workdir=%s",
            base, upper, work);
    require(mkdir(quota, 0700) == 0 &&
                mount("tmpfs", quota, "tmpfs", 0, "nr_inodes=5") == 0,
            "mount a quota-limited overlay upper");
    require(mkdir(upper, 0700) == 0 && mkdir(work, 0700) == 0,
            "create quota upper and work");
    int native = open(upper, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    int low = open(lower, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    require(native >= 0 && low >= 0, "open native layer directories");
    int old = openat(native, "target", O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    require(old >= 0 && write(old, "old", 3) == 3, "seed the upper target");
    close(old);

    require(mount("overlay", mountpoint, "overlay", 0, options) == 0,
            "mount overlay for partial whiteout effects");
    int merged = open(mountpoint, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    require(merged >= 0, "open quota-limited merged view");
    int source = openat(merged, "payload", O_RDWR | O_CLOEXEC);
    int target = openat(merged, "target", O_RDONLY | O_CLOEXEC);
    require(source >= 0 && target >= 0, "retain source and target before replacement");
    require(syscall(SYS_renameat2, merged, "payload", merged, "target", 0) == -1 &&
                errno == ENOSPC,
            "rename moves the upper but cannot allocate its source whiteout");
    int exposed = openat(merged, "payload", O_RDONLY | O_CLOEXEC);
    int moved = openat(merged, "target", O_RDONLY | O_CLOEXEC);
    require(exposed >= 0 && moved >= 0, "look up the exposed lower and moved source");
    char bytes[8];
    require(pwrite(source, "move!", 5, 0) == 5 &&
                pread(moved, bytes, sizeof bytes, 0) == 5 && !memcmp(bytes, "move!", 5),
            "target follows the original source object");
    require(pread(exposed, bytes, sizeof bytes, 0) == 5 && !memcmp(bytes, "lower", 5),
            "revealed lower is distinct from the promoted old source");
    require(pread(target, bytes, sizeof bytes, 0) == 3 && !memcmp(bytes, "old", 3),
            "replaced target fd retains its old object");
    close(exposed);
    close(moved);
    close(source);
    close(target);
    require(unlinkat(native, "target", 0) == 0, "unlink the moved upper file natively");
    struct stat missing;
    require(fstatat(merged, "target", &missing, 0) == -1 && errno == ENOENT,
            "revalidate the merged cache after native removal");

    require(mkdirat(low, "sub", 0755) == 0 && mkdirat(native, "sub", 0700) == 0,
            "make a merged empty directory over a lower directory");
    int spare = openat(native, "spare", O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    require(spare >= 0, "exhaust remaining upper inode");
    close(spare);
    int dir = openat(merged, "sub", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    require(dir >= 0, "retain empty merged directory");
    require(unlinkat(merged, "sub", AT_REMOVEDIR) == -1 && errno == ENOSPC,
            "rmdir removes upper but fails to install its whiteout");
    exposed = openat(merged, "sub", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    struct stat before, after;
    require(exposed >= 0 && fstat(dir, &before) == 0 && fstat(exposed, &after) == 0 &&
                before.st_ino != after.st_ino && (before.st_mode & 0777) == 0700 &&
                (after.st_mode & 0777) == 0755,
            "rmdir exposes a new lower binding and retains the removed directory");
    close(dir);
    close(exposed);
    close(merged);
    require(umount(mountpoint) == 0, "unmount partial-effect overlay");
    require(unlinkat(native, "spare", 0) == 0 && unlinkat(low, "sub", AT_REMOVEDIR) == 0,
            "clean up native layer fixtures");
    close(native);
    close(low);
    require(umount(quota) == 0 && rmdir(quota) == 0, "unmount quota upper");
}

static void check_tmpfs_write_timestamps(const char *base, const char *mountpoint)
{
    char storage[128], upper[160], work[160], options[640], mounted_file[160], copied[192];
    snprintf(storage, sizeof storage, "%s/memory", base);
    snprintf(upper, sizeof upper, "%s/upper", storage);
    snprintf(work, sizeof work, "%s/work", storage);
    snprintf(options, sizeof options, "lowerdir=%s/lo\\:wer\\,layer,upperdir=%s,workdir=%s",
             base, upper, work);
    snprintf(mounted_file, sizeof mounted_file, "%s/payload", mountpoint);
    snprintf(copied, sizeof copied, "%s/payload", upper);
    require(mkdir(storage, 0700) == 0, "create tmpfs mountpoint");
    require(mount("tmpfs", storage, "tmpfs", 0, NULL) == 0, "mount tmpfs for overlay upper");
    require(mkdir(upper, 0700) == 0 && mkdir(work, 0700) == 0, "create tmpfs upper and work");
    require(mount("overlay", mountpoint, "overlay", 0, options) == 0, "mount overlay with tmpfs upper");

    int fd = open(mounted_file, O_WRONLY | O_CLOEXEC);
    require(fd >= 0 && write(fd, "first", 5) == 5, "copy up to tmpfs by writing");
    struct stat first, written, closed;
    require(fstat(fd, &first) == 0, "stat after copy-up write");
    advance_realtime_clock(2);
    require(write(fd, "second", 6) == 6, "write to copied-up file");
    require(fstat(fd, &written) == 0 && written.st_size == 11, "stat after second write");
    require(timespec_gt(written.st_ctim, first.st_ctim) &&
                timespec_gt(written.st_mtim, first.st_mtim),
            "overlay write advances tmpfs timestamps before close");
    advance_realtime_clock(2);
    require(close(fd) == 0 && stat(copied, &closed) == 0, "close and stat tmpfs upper file");
    require(closed.st_ctim.tv_sec == written.st_ctim.tv_sec &&
                closed.st_ctim.tv_nsec == written.st_ctim.tv_nsec &&
                closed.st_mtim.tv_sec == written.st_mtim.tv_sec &&
                closed.st_mtim.tv_nsec == written.st_mtim.tv_nsec,
            "closing overlay file preserves tmpfs write timestamps");

    require(umount(mountpoint) == 0 && umount(storage) == 0 && rmdir(storage) == 0,
            "unmount overlay and tmpfs");
    puts("overlay tmpfs write timestamps passed");
}

int main(void)
{
    char base[] = "/overlay-mount-XXXXXX";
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

    check_xattr_copy_up(base, upper, payload);
    check_nested_copy_up(base, upper, lower);
    check_partial_whiteout_effects(base, upper, lower);
    check_tmpfs_write_timestamps(base, upper);

    require(unlink(payload) == 0 && rmdir(lower) == 0 &&
                rmdir(upper) == 0 && rmdir(base) == 0,
            "remove overlay test files");
    puts("overlay mount APIs passed");
    return 0;
}
