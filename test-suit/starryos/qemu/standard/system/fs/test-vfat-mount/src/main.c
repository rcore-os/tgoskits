#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

#define FIXTURE "/tmp/vfat-mount-test"
#define VOLUME FIXTURE "/volume.img"
#define BLOCK_NODE FIXTURE "/block"
#define MOUNTPOINT FIXTURE "/mnt"
#define DATA_FILE MOUNTPOINT "/value.txt"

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

static void require(int condition, const char *operation)
{
    if (!condition) {
        fprintf(stderr, "FAIL: %s: %s\n", operation, strerror(errno));
        exit(1);
    }
}

/* The cross libc has no linux/loop.h. Keep the fixed-width Linux UAPI layout. */
struct loop_info64 {
    uint64_t lo_device, lo_inode, lo_rdevice, lo_offset, lo_sizelimit;
    uint32_t lo_number, lo_encrypt_type, lo_encrypt_key_size, lo_flags;
    uint8_t lo_file_name[64], lo_crypt_name[64], lo_encrypt_key[32];
    uint64_t lo_init[2];
};
_Static_assert(sizeof(struct loop_info64) == 232, "Linux loop_info64 ABI");

static void release_loop(int fd, const char *path)
{
    require(ioctl(fd, LOOP_CLR_FD, 0) == 0, "request loop autoclear");
    require(close(fd) == 0, "close loop device");

    /* No other opener remains in this fixture. Verify release before a
     * subsequent mount or sync can reclaim stale filesystem caches. */
    struct loop_info64 info;
    int probe = open(path, O_RDONLY | O_CLOEXEC);
    require(probe >= 0, "reopen loop device");
    errno = 0;
    if (ioctl(probe, LOOP_GET_STATUS64, &info) != -1 || errno != ENXIO) {
        fprintf(stderr, "FAIL: %s expected unbound loop device (errno=%d)\n", path, errno);
        exit(EXIT_FAILURE);
    }
    require(close(probe) == 0, "close loop probe");
}

static void put_u16(uint8_t *field, uint16_t value)
{
    field[0] = value & 0xff;
    field[1] = value >> 8;
}

static void make_volume(int fd)
{
    const int sectors = 32768;
    const int fat_sectors = 128;
    require(ftruncate(fd, sectors * 512) == 0, "size sparse FAT16 image");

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
    require(pwrite(fd, boot, sizeof boot, 0) == sizeof boot,
            "write FAT16 boot sector");
    require(pwrite(fd, reserved_entries, sizeof reserved_entries, 512) ==
                sizeof reserved_entries &&
            pwrite(fd, reserved_entries, sizeof reserved_entries, (1 + fat_sectors) * 512) ==
                sizeof reserved_entries,
            "initialize reserved entries in both FAT copies");
}

static void check_registry(void)
{
    FILE *types = fopen("/proc/filesystems", "r");
    require(types != NULL, "open registered filesystem list");
    int ext4 = 0, vfat = 0, tmpfs = 0;
    char line[128];
    while (fgets(line, sizeof line, types) != NULL) {
        ext4 |= strcmp(line, "\text4\n") == 0;
        vfat |= strcmp(line, "\tvfat\n") == 0;
        tmpfs |= strcmp(line, "nodev\ttmpfs\n") == 0;
    }
    fclose(types);
    require(ext4 && vfat && tmpfs, "registry classifies block and nodev filesystems");
    int fsfd = syscall(SYS_fsopen, "ext4", 0);
    require(fsfd >= 0, "fsopen accepts listed ext4 type");
    close(fsfd);
}

/*
 * Reuse this mount batch for the real native-tmpfs -> Starry loop -> ext4
 * route. The shared system prebuild stages mkfs.ext4 when this case is selected.
 * No journal/fork endpoint is needed for this synchronous backing contract.
 */
static void test_native_resident_ext4(void)
{
    const char *image_path = FIXTURE "/ext4.img";
    const char *block_path = FIXTURE "/ext4-block";
    int image = open(image_path, O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    require(image >= 0 && ftruncate(image, 16 * 1024 * 1024) == 0,
            "size native tmpfs ext4 image");
    pid_t child = fork();
    require(child >= 0, "start the guest ext4 formatter");
    if (child == 0) {
        execl("/sbin/mkfs.ext4", "mkfs.ext4", "-q", "-F", "-b", "4096",
              "-I", "256", "-O", "none,filetype,extent", image_path, (char *)NULL);
        perror("exec /sbin/mkfs.ext4");
        _exit(127);
    }
    int status;
    require(waitpid(child, &status, 0) == child, "wait for mkfs.ext4");
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: mkfs.ext4 wait status %#x\n", status);
        exit(EXIT_FAILURE);
    }
    require(mknod(block_path, S_IFBLK | 0600, makedev(7, 14)) == 0,
            "create ext4 loop block inode");
    int loop = open(block_path, O_RDWR | O_CLOEXEC);
    require(loop >= 0 && ioctl(loop, LOOP_SET_FD, image) == 0,
            "bind the concrete native resident backing");
    require(close(image) == 0 && unlink(image_path) == 0,
            "loop retains backing after the original fd and name are gone");
    require(mount(block_path, MOUNTPOINT, "ext4", 0, NULL) == 0,
            "mount ext4 through the original Starry loop route");

    int dir = open(MOUNTPOINT, O_PATH | O_DIRECTORY | O_CLOEXEC);
    require(dir >= 0, "retain native-loop ext4 directory");
    const struct {
        uint64_t flags, mode, resolve;
    } how = {O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600, RESOLVE_BENEATH};
    int fd = syscall(SYS_openat2, dir, "scoped", &how, sizeof how);
    require(fd >= 0, "scoped create on native tmpfs loop ext4");
    require(write(fd, "resident", 8) == 8 && fsync(fd) == 0,
            "write and sync the scoped ext4 file");
    char bytes[8];
    require(pread(fd, bytes, sizeof bytes, 0) == sizeof bytes &&
                memcmp(bytes, "resident", sizeof bytes) == 0,
            "read the exact scoped ext4 file");
    errno = 0;
    require(syscall(SYS_openat2, dir, "scoped", &how, sizeof how) == -1 &&
                errno == EEXIST, "exclusive create preserves an installed name");
    require(close(fd) == 0 && close(dir) == 0 && umount(MOUNTPOINT) == 0,
            "release native-loop ext4 file and mount");
    release_loop(loop, block_path);
    require(unlink(block_path) == 0, "remove ext4 loop block inode");
}

int main(void)
{
    check_registry();
    require(mkdir(FIXTURE, 0700) == 0, "create mount fixture directory");
    require(mount("tmpfs", FIXTURE, "tmpfs", 0, NULL) == 0 &&
                mkdir(MOUNTPOINT, 0700) == 0,
            "use the actual native tmpfs resident producer for loop images");
    int image = open(VOLUME, O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    require(image >= 0, "create sparse FAT image");
    make_volume(image);
    require(mknod(BLOCK_NODE, S_IFBLK | 0600, makedev(7, 15)) == 0,
            "create alternate loop block node");
    int loop = open(BLOCK_NODE, O_RDWR | O_CLOEXEC);
    require(loop >= 0 && ioctl(loop, LOOP_SET_FD, image) == 0,
            "bind the image through the alternate block inode");

    errno = 0;
    require(mount(VOLUME, MOUNTPOINT, "vfat", 0, NULL) == -1 && errno == ENOTBLK,
            "vfat rejects a regular file as a block source");
    require(mount(BLOCK_NODE, MOUNTPOINT, "vfat", 0, NULL) == 0,
            "mount VFAT through the registered block driver");
    int dir = open(MOUNTPOINT, O_PATH | O_DIRECTORY | O_CLOEXEC);
    require(dir >= 0, "hold the mounted VFAT directory");
    const struct {
        uint64_t flags, mode, resolve;
    } how = {O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600, RESOLVE_BENEATH};
    int file = syscall(SYS_openat2, dir, "value.txt", &how, sizeof how);
    require(file >= 0 && write(file, "vfat", 4) == 4, "write file through scoped VFAT open");
    struct stat before, after;
    require(fstat(file, &before) == 0 &&
                fstatat(dir, "VALUE.TXT", &after, 0) == 0 && before.st_ino == after.st_ino,
            "case aliases share the same VFAT object");
    /* A valid 208-character name needs 16 LFN records plus one short record.
     * FAT16 cannot extend this one-sector root, even after freeing the source. */
    char too_long_for_root[209];
    memset(too_long_for_root, 'a', sizeof too_long_for_root - 1);
    too_long_for_root[sizeof too_long_for_root - 1] = 0;
    require(fsync(file) == 0, "persist the source before exhausting root slots");
    errno = 0;
    require(renameat(dir, "value.txt", dir, too_long_for_root) == -1 &&
                (errno == EIO || errno == ENOSPC),
            "reject a rename that cannot fit in the fixed FAT16 root");
    char original[4];
    require(pread(file, original, sizeof original, 0) == sizeof original &&
                memcmp(original, "vfat", sizeof original) == 0 &&
                pwrite(file, "v", 1, 0) == 1 && fsync(file) == 0,
            "failed rename preserves the open VFAT file");
    require(fstatat(dir, "value.txt", &after, 0) == 0 && after.st_ino == before.st_ino,
            "failed rename preserves the source name and identity");
    require(mkdirat(dir, "child", 0700) == 0, "create VFAT subdirectory");
    int child = openat(dir, "child", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    require(child >= 0, "open VFAT subdirectory");
    errno = 0;
    require(renameat(dir, "child", dir, too_long_for_root) == -1 &&
                (errno == EIO || errno == ENOSPC),
            "reject an oversized directory rename");
    char entries[512];
    require(syscall(SYS_getdents64, child, entries, sizeof entries) > 0,
            "failed rename preserves the open VFAT directory");
    require(close(child) == 0 && unlinkat(dir, "child", AT_REMOVEDIR) == 0,
            "remove original directory after failed rename");
    require(renameat(dir, "VALUE.TXT", dir, "long filename.txt") == 0,
            "rename an open VFAT file");
    int replacement = openat(dir, "value.txt", O_CREAT | O_EXCL | O_RDWR, 0600);
    require(replacement >= 0 && write(replacement, "new", 3) == 3 &&
                write(file, "!", 1) == 1 && fsync(file) == 0,
            "write both the moved file and its replacement");
    require(fstatat(dir, "LONGFI~1.TXT", &after, 0) == 0 &&
                before.st_ino == after.st_ino && after.st_size == 5 &&
                fstat(replacement, &after) == 0 && after.st_size == 3,
            "short alias follows the moved cursor without changing its replacement");
    char fresh[3];
    require(pread(replacement, fresh, sizeof fresh, 0) == sizeof fresh &&
                memcmp(fresh, "new", sizeof fresh) == 0,
            "old cursor cannot overwrite replacement data");
    errno = 0;
    require(unlinkat(dir, "value.txt", 0) == -1 && errno == EBUSY,
            "refuse to free clusters belonging to an open VFAT file");
    close(replacement);
    close(file);
    require(unlinkat(dir, "value.txt", 0) == 0 &&
                renameat(dir, "long filename.txt", dir, "value.txt") == 0,
            "restore the moved VFAT file before remount");
    require(close(dir) == 0, "release the VFAT directory before unmount");
    require(umount(MOUNTPOINT) == 0, "unmount after writing FAT data");

    int fsfd = syscall(SYS_fsopen, "vfat", 0);
    require(fsfd >= 0, "fsopen accepts listed VFAT type");
    require(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, "source", BLOCK_NODE, 0) == 0 &&
                syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) == 0,
            "configure the same VFAT filesystem through the new API");
    int mountfd = syscall(SYS_fsmount, fsfd, 0, 0);
    require(mountfd >= 0, "create detached VFAT mount");
    close(fsfd);
    require(syscall(SYS_move_mount, mountfd, "", AT_FDCWD, MOUNTPOINT,
                    MOVE_MOUNT_F_EMPTY_PATH) == 0,
            "attach detached VFAT mount");
    close(mountfd);
    char buf[5];
    file = open(DATA_FILE, O_RDONLY | O_CLOEXEC);
    require(file >= 0 && read(file, buf, sizeof buf) == sizeof buf &&
                memcmp(buf, "vfat!", sizeof buf) == 0,
            "read bytes persisted by the legacy VFAT mount");
    close(file);
    require(umount(MOUNTPOINT) == 0, "unmount VFAT");
    release_loop(loop, BLOCK_NODE);
    require(close(image) == 0, "close VFAT image");
    test_native_resident_ext4();
    require(unlink(VOLUME) == 0, "unlink VFAT image");
    require(unlink(BLOCK_NODE) == 0, "unlink VFAT loop node");
    require(rmdir(MOUNTPOINT) == 0, "remove filesystem mountpoint");
    require(umount(FIXTURE) == 0, "unmount fixture tmpfs");
    require(rmdir(FIXTURE) == 0, "remove fixture directory");
    puts("VFAT mount APIs and registry passed");
    return 0;
}
