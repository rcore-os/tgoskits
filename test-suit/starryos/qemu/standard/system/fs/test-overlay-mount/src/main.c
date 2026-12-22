#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/xattr.h>
#include <unistd.h>

#define FSOPEN_CLOEXEC 0x00000001
#define FSCONFIG_SET_STRING 1
#define FSCONFIG_CMD_CREATE 6
#define FSMOUNT_CLOEXEC 0x00000001
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004

static int checked(int condition, const char *operation)
{
    if (!condition)
        fprintf(stderr, "FAIL: %s: %s\n", operation, strerror(errno));
    return condition;
}

#define REQUIRE(condition, operation) \
    do { if (!checked((condition), (operation))) goto cleanup; } while (0)
#define RELEASE(call, operation) \
    do { \
        errno = 0; \
        int released = (call) == 0; \
        CHECK_CLEANUP(released, operation); \
        if (!released) failed = 1; \
    } while (0)
#define REQUIRE_RELEASE(call, operation) \
    do { \
        errno = 0; \
        int released = (call) == 0; \
        CHECK_CLEANUP(released, operation); \
        if (!released) goto cleanup; \
    } while (0)

static int close_owned(int *fd)
{
    int value = *fd;
    *fd = -1;
    return value < 0 ? 0 : close(value);
}

static int unmount_owned(const char *path, int *mounted)
{
    if (!*mounted) return 0;
    int result = umount(path);
    if (result == 0) *mounted = 0;
    return result;
}

/* A failed copy-up may still have materialized the upper entry. */
static int remove_copy(const char *path, int directory)
{
    int result = directory ? rmdir(path) : unlink(path);
    return result == 0 || errno == ENOENT ? 0 : -1;
}

static int check_mount(const char *path)
{
    int fd = -1, unexpected = -1, failed = 1;
    int dir = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    REQUIRE(dir >= 0, "open overlay root");
    fd = openat(dir, "payload", O_RDONLY | O_CLOEXEC);
    REQUIRE(fd >= 0, "open lower-layer file through overlay");
    char buffer[8];
    REQUIRE(read(fd, buffer, sizeof buffer) == 5 && memcmp(buffer, "lower", 5) == 0,
            "read lower-layer contents");
    REQUIRE_RELEASE(close_owned(&fd), "close lower-layer file");
    unexpected = openat(dir, "payload", O_WRONLY);
    REQUIRE(unexpected == -1 && errno == EROFS, "lower-only overlay rejects writes");
    failed = 0;
cleanup:
    RELEASE(close_owned(&unexpected), "close unexpected writable file");
    RELEASE(close_owned(&fd), "close lower-layer file");
    RELEASE(close_owned(&dir), "close overlay root");
    return failed;
}

static int check_xattr_copy_up(const char *base, const char *mountpoint, const char *lower_payload)
{
    char writable[PATH_MAX], work[PATH_MAX], options[3 * PATH_MAX + 64];
    char copied[PATH_MAX + sizeof("/payload")], mounted_file[PATH_MAX + sizeof("/payload")];
    int failed = 1, made_upper = 0, made_work = 0, mounted = 0, fd = -1;
    snprintf(writable, sizeof writable, "%s/writable", base);
    snprintf(work, sizeof work, "%s/work", base);
    snprintf(options, sizeof options, "lowerdir=%s/lo\\:wer\\,layer,upperdir=%s,workdir=%s",
            base, writable, work);
    snprintf(copied, sizeof copied, "%s/payload", writable);
    snprintf(mounted_file, sizeof mounted_file, "%s/payload", mountpoint);
    REQUIRE((made_upper = mkdir(writable, 0700) == 0), "create overlay upper");
    REQUIRE((made_work = mkdir(work, 0700) == 0), "create overlay work directory");
    REQUIRE(setxattr(lower_payload, "user.fixture", "lower", 5, XATTR_CREATE) == 0,
            "create lower file attribute");
    REQUIRE((mounted = mount("overlay", mountpoint, "overlay", 0, options) == 0),
            "mount writable overlay");

    char value[16];
    REQUIRE(getxattr(mounted_file, "user.fixture", value, sizeof value) == 5 &&
                memcmp(value, "lower", 5) == 0,
            "read lower attribute through overlay");
    fd = open(mounted_file, O_WRONLY | O_CLOEXEC);
    REQUIRE(fd >= 0 && write(fd, "upper", 5) == 5, "copy up by writing file data");
    REQUIRE_RELEASE(close_owned(&fd), "close copied file");
    REQUIRE(getxattr(copied, "user.fixture", value, sizeof value) == 5 &&
                memcmp(value, "lower", 5) == 0,
            "regular copy-up preserves the lower attribute");

    REQUIRE(setxattr(mounted_file, "user.fixture", "upper", 5, XATTR_REPLACE) == 0,
            "replace the visible upper attribute");
    REQUIRE(getxattr(lower_payload, "user.fixture", value, sizeof value) == 5 &&
                memcmp(value, "lower", 5) == 0,
            "replacing an overlay attribute leaves the lower unchanged");
    REQUIRE(removexattr(mounted_file, "user.fixture") == 0, "remove overlay attribute");
    REQUIRE(getxattr(mounted_file, "user.fixture", value, sizeof value) == -1 &&
                errno == ENODATA,
            "removed attribute stays hidden by the upper inode");

    REQUIRE_RELEASE(unmount_owned(mountpoint, &mounted), "unmount writable overlay");
    REQUIRE_RELEASE(unlink(copied), "remove copied overlay payload");
    failed = 0;
cleanup:
    RELEASE(close_owned(&fd), "close copied file");
    RELEASE(unmount_owned(mountpoint, &mounted), "unmount writable overlay");
    if (made_upper) RELEASE(remove_copy(copied, 0), "remove remaining copy-up payload");
    if (made_work) RELEASE(rmdir(work), "remove overlay work directory");
    if (made_upper) RELEASE(rmdir(writable), "remove overlay upper directory");
    return failed;
}

static int check_nested_copy_up(const char *base, const char *mountpoint, const char *lower)
{
    char upper[PATH_MAX], work[PATH_MAX], options[3 * PATH_MAX + 64];
    char copied[PATH_MAX + sizeof("/sub")];
    int failed = 1, made_upper = 0, made_work = 0, made_sub = 0, mounted = 0;
    int lower_dir = -1, upper_dir = -1, merged = -1, held = -1;
    snprintf(upper, sizeof upper, "%s/nested-upper", base);
    snprintf(work, sizeof work, "%s/nested-work", base);
    snprintf(options, sizeof options, "lowerdir=%s/lo\\:wer\\,layer,upperdir=%s,workdir=%s",
            base, upper, work);
    snprintf(copied, sizeof copied, "%s/sub", upper);
    REQUIRE((made_upper = mkdir(upper, 0700) == 0), "create nested upper directory");
    REQUIRE((made_work = mkdir(work, 0700) == 0), "create nested work directory");
    lower_dir = open(lower, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    REQUIRE(lower_dir >= 0, "open native lower directory");
    REQUIRE((made_sub = mkdirat(lower_dir, "sub", 0755) == 0), "create lower-only directory");

    REQUIRE((mounted = mount("overlay", mountpoint, "overlay", 0, options) == 0),
            "mount overlay with a lower-only child directory");
    merged = open(mountpoint, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    REQUIRE(merged >= 0, "open merged root");
    held = openat(merged, "sub", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    REQUIRE(held >= 0, "open lower-only child through overlay");
    struct stat before, after;
    REQUIRE(fstat(held, &before) == 0, "stat held lower-only directory");
    REQUIRE(fchmod(held, 0700) == 0, "copy up the held directory on chmod");
    REQUIRE(fstat(held, &after) == 0 && after.st_ino == before.st_ino &&
                (after.st_mode & 0777) == 0700,
            "the held directory keeps its inode and uses the updated upper mode");

    upper_dir = open(upper, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    REQUIRE(upper_dir >= 0, "open native upper directory");
    REQUIRE(fstatat(upper_dir, "sub", &after, 0) == 0 && (after.st_mode & 0777) == 0700,
            "chmod materializes and changes the native upper");
    REQUIRE(fstatat(lower_dir, "sub", &after, 0) == 0 && (after.st_mode & 0777) == 0755,
            "copy-up does not change the native lower");
    REQUIRE_RELEASE(close_owned(&held), "close held lower-only child");
    REQUIRE_RELEASE(close_owned(&merged), "close merged root");
    REQUIRE_RELEASE(unmount_owned(mountpoint, &mounted), "unmount nested copy-up overlay");
    REQUIRE(unlinkat(upper_dir, "sub", AT_REMOVEDIR) == 0,
            "remove copied subdirectory from upper");
    failed = 0;
cleanup:
    RELEASE(close_owned(&upper_dir), "close native upper directory");
    RELEASE(close_owned(&held), "close held lower-only child");
    RELEASE(close_owned(&merged), "close merged root");
    RELEASE(unmount_owned(mountpoint, &mounted), "unmount nested copy-up overlay");
    if (made_upper) RELEASE(remove_copy(copied, 1), "remove any remaining upper subdirectory");
    if (made_sub) RELEASE(unlinkat(lower_dir, "sub", AT_REMOVEDIR), "remove native lower subdirectory");
    RELEASE(close_owned(&lower_dir), "close native lower directory");
    if (made_work) RELEASE(rmdir(work), "remove nested work directory");
    if (made_upper) RELEASE(rmdir(upper), "remove nested upper directory");
    return failed;
}

static int check_partial_whiteout_effects(const char *base, const char *mountpoint,
                                           const char *lower)
{
    char quota[PATH_MAX], upper[PATH_MAX + sizeof("/upper")];
    char work[PATH_MAX + sizeof("/work")], options[3 * PATH_MAX + 64];
    int failed = 1, made_quota = 0, quota_mounted = 0, mounted = 0, made_sub = 0;
    int native = -1, low = -1, old = -1, merged = -1, source = -1, target = -1;
    int exposed = -1, moved = -1, spare = -1, dir = -1;
    snprintf(quota, sizeof quota, "%s/quota", base);
    snprintf(upper, sizeof upper, "%s/upper", quota);
    snprintf(work, sizeof work, "%s/work", quota);
    snprintf(options, sizeof options, "lowerdir=%s/lo\\:wer\\,layer,upperdir=%s,workdir=%s",
            base, upper, work);
    REQUIRE((made_quota = mkdir(quota, 0700) == 0), "create quota mountpoint");
    REQUIRE((quota_mounted = mount("tmpfs", quota, "tmpfs", 0, "nr_inodes=5") == 0),
            "mount a quota-limited overlay upper");
    REQUIRE(mkdir(upper, 0700) == 0 && mkdir(work, 0700) == 0,
            "create quota upper and work");
    native = open(upper, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    low = open(lower, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    REQUIRE(native >= 0 && low >= 0, "open native layer directories");
    old = openat(native, "target", O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    REQUIRE(old >= 0 && write(old, "old", 3) == 3, "seed the upper target");
    REQUIRE_RELEASE(close_owned(&old), "close old descriptor");

    REQUIRE((mounted = mount("overlay", mountpoint, "overlay", 0, options) == 0),
            "mount overlay for partial whiteout effects");
    merged = open(mountpoint, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    REQUIRE(merged >= 0, "open quota-limited merged view");
    source = openat(merged, "payload", O_RDWR | O_CLOEXEC);
    target = openat(merged, "target", O_RDONLY | O_CLOEXEC);
    REQUIRE(source >= 0 && target >= 0, "retain source and target before replacement");
    REQUIRE(syscall(SYS_renameat2, merged, "payload", merged, "target", 0) == -1 &&
                errno == ENOSPC,
            "rename moves the upper but cannot allocate its source whiteout");
    exposed = openat(merged, "payload", O_RDONLY | O_CLOEXEC);
    moved = openat(merged, "target", O_RDONLY | O_CLOEXEC);
    REQUIRE(exposed >= 0 && moved >= 0, "look up the exposed lower and moved source");
    char bytes[8];
    REQUIRE(pwrite(source, "move!", 5, 0) == 5 &&
                pread(moved, bytes, sizeof bytes, 0) == 5 && !memcmp(bytes, "move!", 5),
            "target follows the original source object");
    REQUIRE(pread(exposed, bytes, sizeof bytes, 0) == 5 && !memcmp(bytes, "lower", 5),
            "revealed lower is distinct from the promoted old source");
    REQUIRE(pread(target, bytes, sizeof bytes, 0) == 3 && !memcmp(bytes, "old", 3),
            "replaced target fd retains its old object");
    REQUIRE_RELEASE(close_owned(&exposed), "close exposed descriptor");
    REQUIRE_RELEASE(close_owned(&moved), "close moved descriptor");
    REQUIRE_RELEASE(close_owned(&source), "close source descriptor");
    REQUIRE_RELEASE(close_owned(&target), "close target descriptor");
    REQUIRE(unlinkat(native, "target", 0) == 0, "unlink the moved upper file natively");
    struct stat missing;
    REQUIRE(fstatat(merged, "target", &missing, 0) == -1 && errno == ENOENT,
            "revalidate the merged cache after native removal");

    REQUIRE((made_sub = mkdirat(low, "sub", 0755) == 0) && mkdirat(native, "sub", 0700) == 0,
            "make a merged empty directory over a lower directory");
    spare = openat(native, "spare", O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    REQUIRE(spare >= 0, "exhaust remaining upper inode");
    REQUIRE_RELEASE(close_owned(&spare), "close spare descriptor");
    dir = openat(merged, "sub", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    REQUIRE(dir >= 0, "retain empty merged directory");
    REQUIRE(unlinkat(merged, "sub", AT_REMOVEDIR) == -1 && errno == ENOSPC,
            "rmdir removes upper but fails to install its whiteout");
    exposed = openat(merged, "sub", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    struct stat before, after;
    REQUIRE(exposed >= 0 && fstat(dir, &before) == 0 && fstat(exposed, &after) == 0 &&
                before.st_ino != after.st_ino && (before.st_mode & 0777) == 0700 &&
                (after.st_mode & 0777) == 0755,
            "rmdir exposes a new lower binding and retains the removed directory");
    REQUIRE_RELEASE(close_owned(&dir), "close dir descriptor");
    REQUIRE_RELEASE(close_owned(&exposed), "close exposed descriptor");
    REQUIRE_RELEASE(close_owned(&merged), "close merged descriptor");
    REQUIRE_RELEASE(unmount_owned(mountpoint, &mounted), "unmount partial-effect overlay");
    REQUIRE_RELEASE(unlinkat(native, "spare", 0), "remove quota filler");
    failed = 0;
cleanup:
    RELEASE(close_owned(&exposed), "close exposed directory");
    RELEASE(close_owned(&dir), "close retained directory");
    RELEASE(close_owned(&spare), "close quota filler");
    RELEASE(close_owned(&moved), "close moved file");
    RELEASE(close_owned(&target), "close retained target");
    RELEASE(close_owned(&source), "close source file");
    RELEASE(close_owned(&merged), "close quota merged directory");
    RELEASE(unmount_owned(mountpoint, &mounted), "unmount partial-effect overlay");
    RELEASE(close_owned(&old), "close seeded file");
    if (made_sub) RELEASE(unlinkat(low, "sub", AT_REMOVEDIR), "remove native lower subdirectory");
    RELEASE(close_owned(&low), "close native lower directory");
    RELEASE(close_owned(&native), "close native upper directory");
    RELEASE(unmount_owned(quota, &quota_mounted), "unmount quota upper and discard its files");
    if (made_quota) RELEASE(rmdir(quota), "remove quota mountpoint");
    return failed;
}

int main(void)
{
    TEST_START("test-overlay-mount");
    char base[PATH_MAX];
    int failed = 1, made_base = 0, made_lower = 0, made_target = 0, have_payload = 0;
    int fd = -1, fsfd = -1, mfd = -1, mounted = 0;
    char lower[PATH_MAX], target[PATH_MAX], payload[PATH_MAX + sizeof("/payload")];
    char legacy[PATH_MAX + 32];
    REQUIRE(test_workspace_path(base, sizeof(base), "overlay") == 0, "locate private overlay fixture");
    int lower_len = snprintf(lower, sizeof lower, "%s/lo:wer,layer", base);
    int target_len = snprintf(target, sizeof target, "%s/mount", base);
    REQUIRE(lower_len > 0 && (size_t)lower_len < sizeof lower &&
            target_len > 0 && (size_t)target_len < sizeof target, "build overlay paths");
    snprintf(payload, sizeof payload, "%s/payload", lower);
    snprintf(legacy, sizeof legacy, "lowerdir=%s/lo\\:wer\\,layer", base);

    /* Own the overlay fixtures, mounts and descriptors; close, unmount and remove them on either outcome. */
    REQUIRE((made_base = mkdir(base, 0700) == 0), "create overlay test directory");
    REQUIRE((made_lower = mkdir(lower, 0700) == 0), "create lower layer");
    REQUIRE((made_target = mkdir(target, 0700) == 0), "create overlay mountpoint");
    fd = open(payload, O_WRONLY | O_CREAT | O_EXCL, 0600);
    REQUIRE((have_payload = fd >= 0) && write(fd, "lower", 5) == 5, "write the lower-layer file");
    REQUIRE_RELEASE(close_owned(&fd), "close the lower-layer file");

    REQUIRE((mounted = mount("overlay", target, "overlay", 0, legacy) == 0),
            "legacy mount resolves colon and comma in escaped directory name");
    REQUIRE(check_mount(target) == 0, "check legacy lower-only mount");
    REQUIRE_RELEASE(unmount_owned(target, &mounted), "unmount legacy overlay");

    fsfd = (int)syscall(SYS_fsopen, "overlay", FSOPEN_CLOEXEC);
    REQUIRE(fsfd >= 0, "fsopen overlay");
    REQUIRE(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, "lowerdir+", lower, 0) == 0,
            "configure the modern lower layer using the literal path");
    REQUIRE(syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) == 0,
            "create overlay superblock");
    mfd = (int)syscall(SYS_fsmount, fsfd, FSMOUNT_CLOEXEC, 0);
    REQUIRE(mfd >= 0, "fsmount overlay");
    REQUIRE_RELEASE(close_owned(&fsfd), "close overlay fs context");
    REQUIRE((mounted = syscall(SYS_move_mount, mfd, "", AT_FDCWD, target, MOVE_MOUNT_F_EMPTY_PATH) == 0),
            "attach detached overlay");
    REQUIRE_RELEASE(close_owned(&mfd), "close detached mount descriptor");
    REQUIRE(check_mount(target) == 0, "check modern lower-only mount");
    REQUIRE_RELEASE(unmount_owned(target, &mounted), "unmount modern overlay");

    if (check_xattr_copy_up(base, target, payload) != 0 ||
        check_nested_copy_up(base, target, lower) != 0 ||
        check_partial_whiteout_effects(base, target, lower) != 0)
        goto cleanup;
    failed = 0;
cleanup:
    RELEASE(close_owned(&mfd), "close detached mount descriptor");
    RELEASE(close_owned(&fsfd), "close overlay fs context");
    RELEASE(close_owned(&fd), "close lower payload");
    if (mounted) RELEASE(unmount_owned(target, &mounted), "unmount overlay");
    if (have_payload) RELEASE(unlink(payload), "remove lower payload");
    if (made_target) RELEASE(rmdir(target), "remove overlay mountpoint");
    if (made_lower) RELEASE(rmdir(lower), "remove lower layer");
    if (made_base) RELEASE(rmdir(base), "remove overlay fixture");
    if (!failed && !__cleanup_failure) puts("overlay mount APIs passed");
    return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : failed;
}
