#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

#define LOOP_SET_FD 0x4c00
#define LOOP_CLR_FD 0x4c01
#define LOOP_GET_STATUS64 0x4c05
#define FSCONFIG_SET_STRING 1
#define FSCONFIG_CMD_CREATE 6
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004
#ifndef SYS_openat2
#define SYS_openat2 437
#endif
#ifndef RESOLVE_BENEATH
#define RESOLVE_BENEATH 0x08ULL
#endif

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

/* The cross libc has no linux/loop.h. Keep the fixed-width Linux UAPI layout. */
struct loop_info64 {
    uint64_t lo_device, lo_inode, lo_rdevice, lo_offset, lo_sizelimit;
    uint32_t lo_number, lo_encrypt_type, lo_encrypt_key_size, lo_flags;
    uint8_t lo_file_name[64], lo_crypt_name[64], lo_encrypt_key[32];
    uint64_t lo_init[2];
};
_Static_assert(sizeof(struct loop_info64) == 232, "Linux loop_info64 ABI");

static int release_loop(int *fd, int bound, const char *path)
{
    int failed = 0;
    if (bound)
        RELEASE(ioctl(*fd, LOOP_CLR_FD, 0), "request loop autoclear");
    RELEASE(close_owned(fd), "close loop device");
    if (!bound)
        return failed;

    /* Verify release before a subsequent mount or sync can reclaim stale caches. */
    struct loop_info64 info;
    int probe = open(path, O_RDONLY | O_CLOEXEC);
    CHECK_CLEANUP(probe >= 0, "reopen loop device to verify detach");
    if (probe < 0)
        return 1;
    errno = 0;
    int detached = ioctl(probe, LOOP_GET_STATUS64, &info) == -1 && errno == ENXIO;
    CHECK_CLEANUP(detached, "loop device is unbound");
    if (!detached)
        failed = 1;
    RELEASE(close(probe), "close loop probe");
    return failed;
}

static void put_u16(uint8_t *field, uint16_t value)
{
    field[0] = (uint8_t)(value & 0xff);
    field[1] = (uint8_t)(value >> 8);
}

static int make_volume(int fd)
{
    const uint16_t sectors = 32768;
    const uint16_t fat_sectors = 128;
    REQUIRE(ftruncate(fd, sectors * 512) == 0, "size sparse FAT16 image");

    uint8_t boot[512] = {0xeb, 0x3c, 0x90};
    memcpy(boot + 3, "MSDOS5.0", 8);
    put_u16(boot + 11, 512);         /* bytes per sector */
    boot[13] = 1;                   /* sectors per cluster */
    put_u16(boot + 14, 1);           /* reserved boot sector */
    boot[16] = 2;                   /* number of FAT copies */
    put_u16(boot + 17, 16);          /* fixed root directory entries */
    put_u16(boot + 19, sectors);
    boot[21] = 0xf8;                 /* fixed media */
    put_u16(boot + 22, fat_sectors);
    put_u16(boot + 24, 32);          /* sectors per track */
    put_u16(boot + 26, 64);          /* heads */
    boot[36] = 0x80;
    boot[38] = 0x29;
    memcpy(boot + 43, "NO NAME    ", 11);
    memcpy(boot + 54, "FAT16   ", 8);
    put_u16(boot + 510, 0xaa55);

    uint8_t reserved_entries[] = {0xf8, 0xff, 0xff, 0xff};
    REQUIRE(pwrite(fd, boot, sizeof boot, 0) == sizeof boot,
            "write FAT16 boot sector");
    REQUIRE(pwrite(fd, reserved_entries, sizeof reserved_entries, 512) ==
                sizeof reserved_entries &&
            pwrite(fd, reserved_entries, sizeof reserved_entries, (1 + fat_sectors) * 512) ==
                sizeof reserved_entries,
            "initialize reserved entries in both FAT copies");
    return 0;
cleanup:
    return 1;
}

static int check_registry(void)
{
    FILE *types = fopen("/proc/filesystems", "r");
    REQUIRE(types != NULL, "open registered filesystem list");
    int ext4 = 0, vfat = 0, tmpfs = 0;
    char line[128];
    while (fgets(line, sizeof line, types) != NULL) {
        ext4 |= strcmp(line, "\text4\n") == 0;
        vfat |= strcmp(line, "\tvfat\n") == 0;
        tmpfs |= strcmp(line, "nodev\ttmpfs\n") == 0;
    }
    REQUIRE_RELEASE(fclose(types), "close filesystem registry");
    REQUIRE(ext4 && vfat && tmpfs, "registry classifies block and nodev filesystems");
    int fsfd = (int)syscall(SYS_fsopen, "ext4", 0);
    REQUIRE(fsfd >= 0, "fsopen accepts listed ext4 type");
    REQUIRE_RELEASE(close(fsfd), "close registry probe");
    return 0;
cleanup:
    return 1;
}

/*
 * Reuse this mount batch for the real native-tmpfs -> Starry loop -> ext4
 * route. The shared system prebuild stages mkfs.ext4 when this case is selected.
 * No journal/fork endpoint is needed for this synchronous backing contract.
 */
static int test_native_resident_ext4(const char *fixture, const char *mountpoint)
{
    char image_path[PATH_MAX + sizeof("/ext4.img")], block_path[PATH_MAX + sizeof("/ext4-block")];
    snprintf(image_path, sizeof image_path, "%s/ext4.img", fixture);
    snprintf(block_path, sizeof block_path, "%s/ext4-block", fixture);
    int failed = 1, block = 0, bound = 0, mounted = 0, dir = -1, fd = -1, loop = -1;
    int image = open(image_path, O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    int named = image >= 0;
    REQUIRE(named && ftruncate(image, 16 * 1024 * 1024) == 0,
            "size native tmpfs ext4 image");
    pid_t child = fork();
    REQUIRE(child >= 0, "start the guest ext4 formatter");
    if (child == 0) {
        execl("/sbin/mkfs.ext4", "mkfs.ext4", "-q", "-F", "-b", "4096",
              "-I", "256", "-O", "none,filetype,extent", image_path, (char *)NULL);
        perror("exec /sbin/mkfs.ext4");
        _exit(127);
    }
    int status;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    REQUIRE(waited == child, "wait for mkfs.ext4");
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: mkfs.ext4 wait status %#x\n", status);
        goto cleanup;
    }
    REQUIRE((block = mknod(block_path, S_IFBLK | 0600, makedev(7, 14)) == 0),
            "create ext4 loop block inode");
    loop = open(block_path, O_RDWR | O_CLOEXEC);
    REQUIRE(loop >= 0 && (bound = ioctl(loop, LOOP_SET_FD, image) == 0),
            "bind the concrete native resident backing");
    REQUIRE_RELEASE(close_owned(&image), "close original loop image fd");
    REQUIRE(unlink(image_path) == 0,
            "loop retains backing after the original fd and name are gone");
    named = 0;
    REQUIRE((mounted = mount(block_path, mountpoint, "ext4", 0, NULL) == 0),
            "mount ext4 through the original Starry loop route");

    dir = open(mountpoint, O_PATH | O_DIRECTORY | O_CLOEXEC);
    REQUIRE(dir >= 0, "retain native-loop ext4 directory");
    const struct {
        uint64_t flags, mode, resolve;
    } how = {O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600, RESOLVE_BENEATH};
    fd = (int)syscall(SYS_openat2, dir, "scoped", &how, sizeof how);
    REQUIRE(fd >= 0, "scoped create on native tmpfs loop ext4");
    REQUIRE(write(fd, "resident", 8) == 8 && fsync(fd) == 0,
            "write and sync the scoped ext4 file");
    char bytes[8];
    REQUIRE(pread(fd, bytes, sizeof bytes, 0) == sizeof bytes &&
                memcmp(bytes, "resident", sizeof bytes) == 0,
            "read the exact scoped ext4 file");
    errno = 0;
    int duplicate = (int)syscall(SYS_openat2, dir, "scoped", &how, sizeof how);
    int denied = duplicate == -1 && errno == EEXIST;
    if (duplicate >= 0)
        RELEASE(close(duplicate), "close unexpected duplicate");
    REQUIRE(denied, "exclusive create preserves an installed name");
    failed = 0;
cleanup:
    RELEASE(close_owned(&fd), "close native-loop ext4 file");
    RELEASE(close_owned(&dir), "close native-loop ext4 directory");
    if (mounted) RELEASE(umount(mountpoint), "unmount native-loop ext4");
    if (release_loop(&loop, bound, block_path) != 0) failed = 1;
    if (block) RELEASE(unlink(block_path), "remove ext4 loop block inode");
    RELEASE(close_owned(&image), "close ext4 image");
    if (named) RELEASE(unlink(image_path), "remove ext4 image");
    return failed;
}

int main(void)
{
    TEST_START("test-vfat-mount");
    char fixture[PATH_MAX], volume[PATH_MAX + sizeof("/volume.img")];
    char block_node[PATH_MAX + sizeof("/block")], mountpoint[PATH_MAX + sizeof("/mnt")];
    char data_file[sizeof(mountpoint) + sizeof("/value.txt")];
    int failed = 1, made_fixture = 0, fixture_mounted = 0, made_target = 0;
    int made_volume = 0, made_block = 0, bound = 0, mounted = 0;
    int image = -1, loop = -1, dir = -1, file = -1, child = -1;
    int replacement = -1, fsfd = -1, mountfd = -1;

    /* Own tmpfs, images, loop bindings and data mounts; close/unmount/unbind before removing paths on either outcome. */
    REQUIRE(check_registry() == 0, "check filesystem registry");
    REQUIRE(test_workspace_path(fixture, sizeof fixture, "vfat") == 0, "locate VFAT fixture");
    snprintf(mountpoint, sizeof mountpoint, "%s/mnt", fixture);
    snprintf(volume, sizeof volume, "%s/volume.img", fixture);
    snprintf(block_node, sizeof block_node, "%s/block", fixture);
    snprintf(data_file, sizeof data_file, "%s/value.txt", mountpoint);
    REQUIRE((made_fixture = mkdir(fixture, 0700) == 0), "create mount fixture directory");
    REQUIRE((fixture_mounted = mount("tmpfs", fixture, "tmpfs", 0, NULL) == 0),
            "use the actual native tmpfs resident producer for loop images");
    REQUIRE((made_target = mkdir(mountpoint, 0700) == 0), "create filesystem mountpoint");
    image = open(volume, O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    REQUIRE((made_volume = image >= 0), "create sparse FAT image");
    REQUIRE(make_volume(image) == 0, "populate sparse FAT image");
    REQUIRE((made_block = mknod(block_node, S_IFBLK | 0600, makedev(7, 15)) == 0),
            "create alternate loop block node");
    loop = open(block_node, O_RDWR | O_CLOEXEC);
    REQUIRE(loop >= 0 && (bound = ioctl(loop, LOOP_SET_FD, image) == 0),
            "bind the image through the alternate block inode");

    errno = 0;
    int rejected = mount(volume, mountpoint, "vfat", 0, NULL);
    mounted = rejected == 0;
    REQUIRE(rejected == -1 && errno == ENOTBLK,
            "vfat rejects a regular file as a block source");
    struct stat block_stat, root;
    struct statfs stats;
    REQUIRE(fstat(loop, &block_stat) == 0 && S_ISBLK(block_stat.st_mode) &&
            block_stat.st_rdev == makedev(7, 15), "alternate loop inode retains device identity");
    REQUIRE((mounted = mount(block_node, mountpoint, "vfat", MS_RDONLY, NULL) == 0),
            "mount read-only VFAT");
    REQUIRE(statfs(mountpoint, &stats) == 0 && stats.f_type == 0x4d44 &&
            stat(mountpoint, &root) == 0 && root.st_dev == block_stat.st_rdev,
            "read-only VFAT reports the backing block device");
    file = open(data_file, O_CREAT | O_WRONLY, 0600);
    REQUIRE(file == -1 && errno == EROFS, "read-only VFAT rejects file creation");
    REQUIRE_RELEASE(umount(mountpoint), "unmount read-only VFAT");
    mounted = 0;
    REQUIRE((mounted = mount(block_node, mountpoint, "vfat", 0, NULL) == 0),
            "mount VFAT through the registered block driver");
    REQUIRE(statfs(mountpoint, &stats) == 0 && stats.f_type == 0x4d44 &&
            stat(mountpoint, &root) == 0 && root.st_dev == block_stat.st_rdev,
            "VFAT reports the backing block device");
    dir = open(mountpoint, O_PATH | O_DIRECTORY | O_CLOEXEC);
    REQUIRE(dir >= 0, "hold the mounted VFAT directory");
    const struct {
        uint64_t flags, mode, resolve;
    } how = {O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600, RESOLVE_BENEATH};
    file = (int)syscall(SYS_openat2, dir, "value.txt", &how, sizeof how);
    REQUIRE(file >= 0 && write(file, "vfat", 4) == 4, "write file through scoped VFAT open");
    struct stat before, after;
    REQUIRE(fstat(file, &before) == 0 &&
                fstatat(dir, "VALUE.TXT", &after, 0) == 0 && before.st_ino == after.st_ino,
            "case aliases share the same VFAT object");
    /* A valid 208-character name needs 16 LFN records plus one short record.
     * FAT16 cannot extend this one-sector root, even after freeing the source. */
    char too_long_for_root[209];
    memset(too_long_for_root, 'a', sizeof too_long_for_root - 1);
    too_long_for_root[sizeof too_long_for_root - 1] = 0;
    REQUIRE(fsync(file) == 0, "persist the source before exhausting root slots");
    errno = 0;
    REQUIRE(renameat(dir, "value.txt", dir, too_long_for_root) == -1 &&
                (errno == EIO || errno == ENOSPC),
            "reject a rename that cannot fit in the fixed FAT16 root");
    char original[4];
    REQUIRE(pread(file, original, sizeof original, 0) == sizeof original &&
                memcmp(original, "vfat", sizeof original) == 0 &&
                pwrite(file, "v", 1, 0) == 1 && fsync(file) == 0,
            "failed rename preserves the open VFAT file");
    REQUIRE(fstatat(dir, "value.txt", &after, 0) == 0 && after.st_ino == before.st_ino,
            "failed rename preserves the source name and identity");
    REQUIRE(mkdirat(dir, "child", 0700) == 0, "create VFAT subdirectory");
    child = openat(dir, "child", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    REQUIRE(child >= 0, "open VFAT subdirectory");
    errno = 0;
    REQUIRE(renameat(dir, "child", dir, too_long_for_root) == -1 &&
                (errno == EIO || errno == ENOSPC),
            "reject an oversized directory rename");
    char entries[512];
    REQUIRE(syscall(SYS_getdents64, child, entries, sizeof entries) > 0,
            "failed rename preserves the open VFAT directory");
    REQUIRE_RELEASE(close_owned(&child) == 0 && unlinkat(dir, "child", AT_REMOVEDIR),
            "remove original directory after failed rename");
    REQUIRE(renameat(dir, "VALUE.TXT", dir, "long filename.txt") == 0,
            "rename an open VFAT file");
    replacement = openat(dir, "value.txt", O_CREAT | O_EXCL | O_RDWR, 0600);
    REQUIRE(replacement >= 0 && write(replacement, "new", 3) == 3 &&
                write(file, "!", 1) == 1 && fsync(file) == 0,
            "write both the moved file and its replacement");
    REQUIRE(fstatat(dir, "LONGFI~1.TXT", &after, 0) == 0 &&
                before.st_ino == after.st_ino && after.st_size == 5 &&
                fstat(replacement, &after) == 0 && after.st_size == 3,
            "short alias follows the moved cursor without changing its replacement");
    char fresh[3];
    REQUIRE(pread(replacement, fresh, sizeof fresh, 0) == sizeof fresh &&
                memcmp(fresh, "new", sizeof fresh) == 0,
            "old cursor cannot overwrite replacement data");
    errno = 0;
    REQUIRE(unlinkat(dir, "value.txt", 0) == -1 && errno == EBUSY,
            "refuse to free clusters belonging to an open VFAT file");
    REQUIRE_RELEASE(close_owned(&replacement), "close replacement descriptor");
    REQUIRE_RELEASE(close_owned(&file), "close file descriptor");
    REQUIRE(unlinkat(dir, "value.txt", 0) == 0 &&
                renameat(dir, "long filename.txt", dir, "value.txt") == 0,
            "restore the moved VFAT file before remount");
    REQUIRE_RELEASE(close_owned(&dir), "release the VFAT directory before unmount");
    REQUIRE_RELEASE(umount(mountpoint), "unmount after writing FAT data");
    mounted = 0;

    fsfd = (int)syscall(SYS_fsopen, "vfat", 0);
    REQUIRE(fsfd >= 0, "fsopen accepts listed VFAT type");
    REQUIRE(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, "source", block_node, 0) == 0 &&
                syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) == 0,
            "configure the same VFAT filesystem through the new API");
    mountfd = (int)syscall(SYS_fsmount, fsfd, 0, 0);
    REQUIRE(mountfd >= 0, "create detached VFAT mount");
    REQUIRE_RELEASE(close_owned(&fsfd), "close fsfd descriptor");
    REQUIRE((mounted = syscall(SYS_move_mount, mountfd, "", AT_FDCWD, mountpoint,
                    MOVE_MOUNT_F_EMPTY_PATH) == 0),
            "attach detached VFAT mount");
    REQUIRE_RELEASE(close_owned(&mountfd), "close mountfd descriptor");
    REQUIRE(statfs(mountpoint, &stats) == 0 && stats.f_type == 0x4d44 &&
            stat(mountpoint, &root) == 0 && root.st_dev == block_stat.st_rdev,
            "VFAT reports the backing block device");
    char buf[5];
    file = open(data_file, O_RDONLY | O_CLOEXEC);
    REQUIRE(file >= 0 && read(file, buf, sizeof buf) == sizeof buf &&
                memcmp(buf, "vfat!", sizeof buf) == 0,
            "read bytes persisted by the legacy VFAT mount");
    REQUIRE_RELEASE(close_owned(&file), "close file descriptor");
    REQUIRE_RELEASE(umount(mountpoint), "unmount VFAT");
    mounted = 0;
    int released = release_loop(&loop, bound, block_node);
    bound = 0;
    if (released != 0) goto cleanup;
    REQUIRE_RELEASE(close_owned(&image), "close VFAT image");
    REQUIRE(test_native_resident_ext4(fixture, mountpoint) == 0, "check native resident ext4");
    failed = 0;
cleanup:
    RELEASE(close_owned(&replacement), "close replacement");
    RELEASE(close_owned(&child), "close VFAT subdirectory");
    RELEASE(close_owned(&file), "close VFAT file");
    RELEASE(close_owned(&dir), "close VFAT directory");
    RELEASE(close_owned(&mountfd), "close detached mount descriptor");
    RELEASE(close_owned(&fsfd), "close filesystem context");
    if (mounted) RELEASE(umount(mountpoint), "release remaining VFAT mount");
    if (release_loop(&loop, bound, block_node) != 0) failed = 1;
    if (made_block) RELEASE(unlink(block_node), "remove VFAT block node");
    RELEASE(close_owned(&image), "close VFAT image");
    if (made_volume) RELEASE(unlink(volume), "remove VFAT image");
    if (made_target) RELEASE(rmdir(mountpoint), "remove mountpoint");
    if (fixture_mounted) RELEASE(umount(fixture), "unmount fixture tmpfs");
    if (made_fixture) RELEASE(rmdir(fixture), "remove fixture directory");
    if (!failed && !__cleanup_failure) puts("VFAT mount APIs and registry passed");
    return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : failed;
}
