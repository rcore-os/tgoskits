// SPDX-License-Identifier: GPL-2.0-only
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
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#define FIXTURE "/tmp/vfat-mount-test"
#define VOLUME FIXTURE "/volume.img"
#define BLOCK_NODE FIXTURE "/block"
#define MOUNTPOINT FIXTURE "/mnt"
#define DATA_FILE MOUNTPOINT "/value.txt"
#define OTHER_MOUNT FIXTURE "/other"

#define LOOP_SET_FD 0x4c00
#define LOOP_CLR_FD 0x4c01
#define FSCONFIG_SET_STRING 1
#define FSCONFIG_SET_FLAG 0
#define FSCONFIG_CMD_CREATE 6
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004

static void require(int condition, const char *operation)
{
    if (!condition) {
        fprintf(stderr, "FAIL: %s: %s\n", operation, strerror(errno));
        exit(1);
    }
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
    put_u16(boot + 17, 512);         /* fixed root directory entries */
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

static void check_volume_identity(dev_t expected_device)
{
    struct statfs stats;
    struct stat root;
    require(statfs(MOUNTPOINT, &stats) == 0 && stats.f_type == 0x4d44,
            "VFAT reports MSDOS_SUPER_MAGIC");
    require(stat(MOUNTPOINT, &root) == 0 && root.st_dev == expected_device,
            "VFAT root uses the backing block device identity");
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

int main(void)
{
    check_registry();
    require(mkdir(FIXTURE, 0700) == 0 && mkdir(MOUNTPOINT, 0700) == 0 &&
                mkdir(OTHER_MOUNT, 0700) == 0,
            "create mount fixture directory");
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
    struct stat block_stat;
    require(fstat(loop, &block_stat) == 0 && S_ISBLK(block_stat.st_mode) &&
                block_stat.st_rdev == makedev(7, 15),
            "loop descriptor retains the alternate node's device identity");
    require(syscall(SYS_mount, BLOCK_NODE, MOUNTPOINT, "vfat", MS_RDONLY, NULL) == 0,
            "mount VFAT readonly through the registered block driver");
    check_volume_identity(block_stat.st_rdev);
    errno = 0;
    require(syscall(SYS_mount, BLOCK_NODE, OTHER_MOUNT, "ext4", MS_RDONLY, NULL) == -1 &&
                errno == EBUSY,
            "another filesystem cannot reuse the mounted loop device");
    errno = 0;
    require(open(DATA_FILE, O_CREAT | O_WRONLY, 0600) == -1 && errno == EROFS,
            "readonly VFAT rejects file creation");
    require(syscall(SYS_umount2, MOUNTPOINT, 0) == 0, "release readonly VFAT mount");
    require(syscall(SYS_mount, BLOCK_NODE, MOUNTPOINT, "vfat", 0, NULL) == 0,
            "mount VFAT writable through the registered block driver");
    check_volume_identity(block_stat.st_rdev);
    int file = open(DATA_FILE, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0600);
    require(file >= 0 && write(file, "vfat", 4) == 4, "write file through legacy mount");
    close(file);
    require(umount(MOUNTPOINT) == 0, "unmount after writing FAT data");

    int fsfd = syscall(SYS_fsopen, "vfat", 0);
    require(fsfd >= 0, "fsopen accepts listed VFAT type");
    require(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_FLAG, "ro", NULL, 0) == 0,
            "request readonly VFAT for the new mount API");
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
    check_volume_identity(block_stat.st_rdev);
    char buf[4];
    file = open(DATA_FILE, O_RDONLY | O_CLOEXEC);
    require(file >= 0 && read(file, buf, sizeof buf) == sizeof buf &&
                memcmp(buf, "vfat", sizeof buf) == 0,
            "read bytes persisted by the legacy VFAT mount");
    close(file);
    require(umount(MOUNTPOINT) == 0 && ioctl(loop, LOOP_CLR_FD, 0) == 0,
            "release VFAT mount and loop binding");
    close(loop);
    close(image);
    require(unlink(VOLUME) == 0 && unlink(BLOCK_NODE) == 0 &&
                rmdir(MOUNTPOINT) == 0 && rmdir(OTHER_MOUNT) == 0 &&
                rmdir(FIXTURE) == 0,
            "remove VFAT test fixture");
    puts("VFAT mount APIs and registry passed");
    return 0;
}
