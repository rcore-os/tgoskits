#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>
#include <sched.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/syscall.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/statvfs.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

#define BUF_SIZE 65536
#define MSDOS_SUPER_MAGIC 0x4d44

static long remount_tmp(unsigned long flags) {
    return syscall(SYS_mount, NULL, "/tmp", NULL, MS_REMOUNT | flags, NULL);
}

static void release(long result, const char *operation, int *failed)
{
    CHECK_CLEANUP(result == 0, operation);
    if (result != 0)
        *failed = 1;
}

/* Mount options are namespace local; the last field is Starry's separate shared
 * superblock policy. Read only that field for rollback, not the local flags. */
static int read_superblock_readonly(const char *target, int *readonly)
{
    FILE *mountinfo = fopen("/proc/self/mountinfo", "r");
    if (mountinfo == NULL) return -1;
    char line[4096], path[PATH_MAX], options[32];
    int found = 0;
    while (fgets(line, sizeof(line), mountinfo) != NULL) {
        const char *super = strstr(line, " - ");
        if (super == NULL ||
            sscanf(line, "%*s %*s %*s %*s %4095s", path) != 1 ||
            strcmp(target, path) != 0 ||
            sscanf(super + 3, "%*s %*s %31s", options) != 1)
            continue;
        if (strcmp(options, "ro") == 0 || strcmp(options, "rw") == 0) {
            *readonly = strcmp(options, "ro") == 0;
            found = 1;
        }
        break;
    }
    int read_error = ferror(mountinfo) ? errno : 0;
    int closed = fclose(mountinfo);
    if (closed != 0) return -1;
    if (!found) {
        errno = read_error ? read_error : EINVAL;
        return -1;
    }
    return 0;
}

static int restore_superblock(const char *target, int readonly)
{
    int current;
    if (read_superblock_readonly(target, &current) != 0)
        return -1;
    if (current != readonly &&
        syscall(SYS_mount, NULL, target, NULL, MS_REMOUNT | (readonly ? MS_RDONLY : 0), NULL) < 0)
        return -1;
    if (read_superblock_readonly(target, &current) != 0)
        return -1;
    if (current != readonly) {
        errno = EIO;
        return -1;
    }
    return 0;
}

static int verify_remount_readonly_transition(void)
{
    char path[PATH_MAX];
    if (test_workspace_path(path, sizeof(path), "remount-transition") != 0) {
        perror("locate remount probe");
        return 1;
    }
    if (remount_tmp(MS_RDONLY) < 0) {
        perror("remount /tmp readonly");
        return 1;
    }

    int failed = 1, writable = 0, created = 0;
    errno = 0;
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd >= 0) {
        created = 1;
        fprintf(stderr, "FAIL: readonly remount still allowed file creation\n");
        goto cleanup;
    }
    if (errno != EROFS) {
        fprintf(stderr, "FAIL: readonly write errno=%d, expected EROFS\n", errno);
        goto cleanup;
    }

    if (remount_tmp(0) < 0) {
        perror("remount /tmp read-write");
        goto cleanup;
    }
    writable = 1;
    fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd < 0) {
        perror("create file after read-write remount");
        goto cleanup;
    }
    created = 1;
    failed = 0;
cleanup:
    if (fd >= 0) release(close(fd), "close remount probe", &failed);
    if (created) {
        if (!writable)
            release(remount_tmp(0), "make /tmp writable to remove unexpected probe", &failed);
        release(unlink(path), "remove remount probe", &failed);
    }
    return failed;
}

static int verify_remount_atime_preservation(void) {
    struct statvfs stat;
    if (remount_tmp(MS_NOATIME) < 0 || remount_tmp(MS_NOSUID) < 0
        || statvfs("/tmp", &stat) < 0) {
        perror("remount /tmp and query access-time policy");
        return 1;
    }
    unsigned long expected = ST_NOSUID | ST_NOATIME;
    if ((stat.f_flag & expected) != expected || (stat.f_flag & ST_RELATIME) != 0) {
        fprintf(stderr, "FAIL: remount discarded the existing atime policy (flags=%#lx)\n",
                stat.f_flag);
        return 1;
    }
    int failed = 0;
    release(remount_tmp(MS_RELATIME), "restore /tmp relatime", &failed);
    return failed;
}

static const char promotion_payload[] = "persisted after readonly promotion";

/* The same permission transition applies to a boot root and a fresh auxiliary
 * mount, regardless of filesystem. Check both the result and subsequent I/O. */
static int verify_readonly_promotion(const char *target, const char *path,
                                     int physically_readonly, int *created)
{
    char contents[sizeof(promotion_payload)] = {0};
    errno = 0;
    int fd = (int)syscall(SYS_openat, AT_FDCWD, path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd >= 0 || errno != EROFS) {
        int failed = 1;
        if (fd >= 0) {
            *created = 1;
            release(close(fd), "close unexpected readonly probe", &failed);
        }
        fprintf(stderr, "FAIL: initial readonly mount accepted writes or returned another error\n");
        return 1;
    }
    errno = 0;
    long result = syscall(SYS_mount, NULL, target, NULL, MS_REMOUNT, NULL);
    if (physically_readonly) {
        if (result != -1 || errno != EACCES) {
            fprintf(stderr, "FAIL: physical readonly promotion errno=%d, expected EACCES\n", errno);
            return 1;
        }
        errno = 0;
        fd = (int)syscall(SYS_openat, AT_FDCWD, path, O_WRONLY | O_CREAT | O_EXCL, 0600);
        if (fd >= 0 || errno != EROFS) {
            int failed = 1;
            if (fd >= 0) {
                *created = 1;
                release(close(fd), "close unexpected promotion probe", &failed);
            }
            fprintf(stderr, "FAIL: failed promotion changed write protection\n");
            return 1;
        }
        return 0;
    }
    if (result < 0) {
        perror("promote readonly filesystem on writable media");
        return 1;
    }
    /* Repeated RW remounts and flag-only changes must preserve write access. */
    if (syscall(SYS_mount, NULL, target, NULL, MS_REMOUNT, NULL) < 0
        || syscall(SYS_mount, NULL, target, NULL, MS_REMOUNT | MS_NOSUID, NULL) < 0) {
        perror("remount an already writable filesystem");
        return 1;
    }
    fd = (int)syscall(SYS_openat, AT_FDCWD, path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd < 0) {
        perror("create payload after writable promotion");
        return 1;
    }
    *created = 1;
    int failed = 0;
    if (syscall(SYS_write, fd, promotion_payload, sizeof(promotion_payload))
                      != (ssize_t)sizeof(promotion_payload)
        || syscall(SYS_fsync, fd) < 0) {
        perror("persist file after writable promotion");
        failed = 1;
    }
    release(close(fd), "close writable promotion payload", &failed);
    if (failed) return 1;
    release(syscall(SYS_mount, NULL, target, NULL, MS_REMOUNT | MS_RDONLY, NULL),
            "restore readonly filesystem", &failed);
    if (failed) return 1;
    fd = (int)syscall(SYS_openat, AT_FDCWD, path, O_RDONLY, 0);
    if (fd < 0 || syscall(SYS_read, fd, contents, sizeof(contents)) != (ssize_t)sizeof(contents)
        || memcmp(contents, promotion_payload, sizeof(promotion_payload)) != 0) {
        fprintf(stderr, "FAIL: writable promotion did not preserve file contents\n");
        failed = 1;
    }
    if (fd >= 0) release(close(fd), "close readonly promotion payload", &failed);
    return failed;
}

static void remove_promotion_payload(const char *target, const char *path, int *failed)
{
    release(syscall(SYS_mount, NULL, target, NULL, MS_REMOUNT, NULL),
            "remount writable to release promotion payload", failed);
    release(unlink(path), "remove promotion payload", failed);
}

/* FatRootFixture boots the FAT root while the MBR payload partition is
 * mounted by the real discovery/probe/automatic-mount path before PID 1. */
static int verify_automounted_partition_identity(void) {
    const char *device = "/dev/vdb1";
    const char *target = "/tmp/automount-device-identity";
    struct stat source, original, alias;
    if (stat(device, &source) < 0 || !S_ISBLK(source.st_mode)
        || stat("/partition", &original) < 0
        || original.st_dev != source.st_rdev) {
        fprintf(stderr, "FAIL: automatic partition mount uses a different device identity\n");
        return 1;
    }
    if (mkdir(target, 0700) < 0) {
        perror("create automatic partition alias");
        return 1;
    }
    if (syscall(SYS_mount, device, target, "ext4", 0, NULL) < 0) {
        perror("reuse automatically mounted partition");
        rmdir(target);
        return 1;
    }
    int failed = stat(target, &alias) < 0 || alias.st_dev != source.st_rdev;
    char header[4];
    int fd = open("/tmp/automount-device-identity/init", O_RDONLY);
    if (fd < 0 || read(fd, header, sizeof(header)) != (ssize_t)sizeof(header)
        || memcmp(header, "\177ELF", sizeof(header)) != 0)
        failed = 1;
    if (fd >= 0) close(fd);
    if (syscall(SYS_umount2, target, 0) < 0 || rmdir(target) < 0)
        failed = 1;
    if (stat("/partition", &alias) < 0 || alias.st_dev != original.st_dev)
        failed = 1;
    if (failed) {
        fprintf(stderr, "FAIL: automatic partition alias lost identity or payload\n");
        return 1;
    }
    puts("AUTOMOUNT_DEVICE_IDENTITY_PASSED");
    return 0;
}

/* The dedicated QEMU profile supplies a real readonly VirtIO block backend.
 * Other profiles still exercise the existing tmpfs transition below. */
static int verify_physical_readonly_mount(void) {
    const char *device = getenv("STARRY_PHYSICAL_READONLY_DEVICE");
    char target[PATH_MAX], path[PATH_MAX + sizeof("/must-not-exist")];
    if (device == NULL) {
        return 0;
    }
    /* Device identity is the contract here; libc selects the architecture's
     * stat syscall and converts its ABI into struct stat. */
    struct stat root_stat, device_stat;
    if (fstatat(AT_FDCWD, "/", &root_stat, 0) < 0
        || fstatat(AT_FDCWD, device, &device_stat, 0) < 0) {
        perror("query physical root and VirtIO identity");
        return 1;
    }
    if (major(root_stat.st_dev) != 259 || minor(root_stat.st_dev) != 0
        || major(device_stat.st_rdev) != 252 || minor(device_stat.st_rdev) != 0) {
        fprintf(stderr, "FAIL: root=%u:%u readonly-device=%u:%u identity mismatch\n",
                major(root_stat.st_dev), minor(root_stat.st_dev),
                major(device_stat.st_rdev), minor(device_stat.st_rdev));
        return 1;
    }
    FILE *diskstats = fopen("/proc/diskstats", "r");
    if (diskstats == NULL) {
        perror("read diskstats");
        return 1;
    }
    int root_named = 0;
    char stats_line[1024];
    while (fgets(stats_line, sizeof(stats_line), diskstats) != NULL) {
        unsigned int device_major, device_minor;
        char name[128];
        if (sscanf(stats_line, "%u %u %127s", &device_major, &device_minor, name) == 3) {
            root_named |= device_major == 259 && device_minor == 0 && strcmp(name, "nvme0n1") == 0;
        }
    }
    if (fclose(diskstats) != 0) {
        perror("close diskstats");
        return 1;
    }
    if (!root_named) {
        fprintf(stderr, "FAIL: root device identity disagrees with diskstats\n");
        return 1;
    }
    if (test_workspace_path(target, sizeof(target), "physical-readonly") != 0 ||
        mkdir(target, 0700) < 0) {
        perror("create physical mountpoint");
        return 1;
    }
    snprintf(path, sizeof(path), "%s/must-not-exist", target);
    int failed = 0, mounted = 0, created = 0;
    errno = 0;
    long initial = syscall(SYS_mount, device, target, "ext4", 0, NULL);
    if (initial != -1 || errno != EACCES) {
        mounted = initial == 0;
        fprintf(stderr, "FAIL: physical readonly RW mount errno=%d, expected EACCES\n", errno);
        failed = 1;
        if (mounted) goto cleanup;
    }
    if (syscall(SYS_mount, device, target, "ext4", MS_RDONLY | MS_NOSUID, NULL) < 0) {
        perror("mount physical readonly ext4");
        failed = 1;
        goto cleanup;
    }
    mounted = 1;
    if (verify_readonly_promotion(target, path, 1, &created) != 0) failed = 1;
    FILE *mounts = fopen("/proc/self/mounts", "r");
    if (mounts == NULL) {
        perror("read mounts after failed promotion");
        failed = 1;
        goto cleanup;
    }
    char line[1024];
    int unchanged = 0;
    while (fgets(line, sizeof(line), mounts) != NULL) {
        char source[256], mountpoint[256], type[64], options[256];
        if (sscanf(line, "%255s %255s %63s %255s", source, mountpoint, type, options) == 4
            && strcmp(mountpoint, target) == 0) {
            int ro = 0, nosuid = 0;
            char *save = NULL;
            for (char *flag = strtok_r(options, ",", &save); flag != NULL;
                 flag = strtok_r(NULL, ",", &save)) {
                ro |= strcmp(flag, "ro") == 0;
                nosuid |= strcmp(flag, "nosuid") == 0;
            }
            unchanged = ro && nosuid;
        }
    }
    release(fclose(mounts), "close mounts", &failed);
    if (!unchanged) {
        fprintf(stderr, "FAIL: failed promotion changed mount flags\n");
        failed = 1;
    }
cleanup:
    if (created) remove_promotion_payload(target, path, &failed);
    if (mounted) release(umount(target), "unmount physical readonly mount", &failed);
    release(rmdir(target), "remove physical readonly mountpoint", &failed);
    if (failed) return 1;
    puts("PHYSICAL_READONLY_MOUNT_PASSED");
    return 0;
}

/* Remount updates the shared VFS superblock state. Native mount reuse must
 * consult that live policy, including when the underlying owner stays writable. */
static int verify_native_superblock_policy(void) {
    if (getenv("STARRY_PHYSICAL_READONLY_DEVICE") == NULL) return 0;
    const char *device = "/dev/nvme0n1";
    char ro_target[PATH_MAX], rw_target[PATH_MAX];
    int failed = 0, root_remounted = 0, ro_mounted = 0, rw_mounted = 0;
    int made_ro = 0, made_rw = 0, initial_root_readonly, root_attempted = 0;
    if (read_superblock_readonly("/", &initial_root_readonly) != 0 ||
        test_workspace_path(ro_target, sizeof(ro_target), "native-ro") != 0 ||
        test_workspace_path(rw_target, sizeof(rw_target), "native-rw") != 0 ||
        !(made_ro = mkdir(ro_target, 0700) == 0) ||
        !(made_rw = mkdir(rw_target, 0700) == 0)) {
        perror("create native reuse mountpoints");
        failed = 1;
        goto cleanup;
    }
    root_attempted = 1;
    if (syscall(SYS_mount, NULL, "/", NULL, MS_REMOUNT | MS_RDONLY, NULL) < 0) {
        perror("remount native root readonly");
        failed = 1;
        goto cleanup;
    }
    root_remounted = 1;
    if (syscall(SYS_mount, device, ro_target, "ext4", MS_RDONLY, NULL) < 0) {
        fprintf(stderr, "FAIL: readonly native superblock reuse errno=%d, expected success\n", errno);
        failed = 1;
    } else {
        ro_mounted = 1;
    }
    errno = 0;
    if (syscall(SYS_mount, device, rw_target, "ext4", 0, NULL) != -1) {
        rw_mounted = 1;
        fprintf(stderr, "FAIL: native RW mount reused readonly superblock, expected EBUSY\n");
        failed = 1;
    } else if (errno != EBUSY) {
        fprintf(stderr, "FAIL: native RW reuse errno=%d, expected EBUSY\n", errno);
        failed = 1;
    }
cleanup:
    if (rw_mounted)
        release(syscall(SYS_umount2, rw_target, 0), "unmount unexpected writable alias", &failed);
    if (ro_mounted)
        release(syscall(SYS_umount2, ro_target, 0), "unmount readonly alias", &failed);
    /* Keep the original explicit RW transition, then restore the shared policy. */
    if (root_remounted)
        release(syscall(SYS_mount, NULL, "/", NULL, MS_REMOUNT, NULL), "remount native root writable", &failed);
    if (root_attempted)
        release(restore_superblock("/", initial_root_readonly), "restore root superblock policy", &failed);
    if (made_rw) release(rmdir(rw_target), "remove native RW mountpoint", &failed);
    if (made_ro) release(rmdir(ro_target), "remove native RO mountpoint", &failed);
    if (!failed) puts("NATIVE_SUPERBLOCK_REUSE_PASSED");
    return failed;
}

/* Start with a fresh readonly superblock on writable media, rather than
 * reusing the writable root's backend and only changing VFS flags. */
static int verify_writable_backend_promotion(void) {
    const char *device = getenv("STARRY_WRITABLE_REMOUNT_DEVICE");
    char target[PATH_MAX], path[PATH_MAX + sizeof("/remount-payload")];
    char contents[sizeof(promotion_payload)] = {0};
    int failed = 0, mounted = 0, fd = -1, created = 0;
    if (device == NULL) return 0;
    if (test_workspace_path(target, sizeof(target), "writable-media") != 0 ||
        mkdir(target, 0700) < 0) {
        perror("create writable-media mountpoint");
        return 1;
    }
    snprintf(path, sizeof(path), "%s/remount-payload", target);
    if (syscall(SYS_mount, device, target, "ext4", MS_RDONLY, NULL) < 0) {
        perror("initial readonly mount on writable media");
        failed = 1;
        goto cleanup;
    }
    mounted = 1;
    if (verify_readonly_promotion(target, path, 0, &created) != 0) {
        failed = 1;
        goto cleanup;
    }
    int unmounted = syscall(SYS_umount2, target, 0) == 0;
    CHECK_CLEANUP(unmounted, "unmount promoted ext4 before verifying persistence");
    if (!unmounted) {
        failed = 1;
        goto cleanup;
    }
    mounted = 0;
    if (syscall(SYS_mount, device, target, "ext4", MS_RDONLY, NULL) < 0) {
        perror("reopen promoted ext4 readonly");
        failed = 1;
        goto cleanup;
    }
    mounted = 1;
    fd = open(path, O_RDONLY);
    if (fd < 0 || read(fd, contents, sizeof(contents)) != (ssize_t)sizeof(contents)
        || memcmp(contents, promotion_payload, sizeof(promotion_payload)) != 0) {
        fprintf(stderr, "FAIL: writable promotion did not preserve the file\n");
        failed = 1;
    }
cleanup:
    if (fd >= 0) release(close(fd), "close writable-media probe", &failed);
    if (created && !mounted) {
        mounted = mount(device, target, "ext4", MS_RDONLY, NULL) == 0;
        CHECK_CLEANUP(mounted, "reopen writable media for cleanup");
        if (!mounted)
            failed = 1;
    }
    if (created && mounted) remove_promotion_payload(target, path, &failed);
    if (mounted) release(umount(target), "unmount writable-media fixture", &failed);
    release(rmdir(target), "remove writable-media mountpoint", &failed);
    if (!failed) puts("WRITABLE_BACKEND_PROMOTION_PASSED");
    return failed;
}

static int verify_native_readonly_vfat(void) {
    const char *device = getenv("STARRY_NATIVE_VFAT_DEVICE");
    if (device == NULL) {
        puts("NATIVE_READONLY_VFAT_MOUNT_SKIPPED: no dedicated QEMU volume configured");
        return 0;
    }

    const char *target = "native-readonly-vfat";
    const char *payload = "native-readonly-vfat/payload.txt";
    const char *new_file = "native-readonly-vfat/denied.txt";
    const char expected[] = "StarryOS native VFAT fixture\n";
    char contents[sizeof(expected)];
    struct statfs underlying, mounted;
    int failed = 0;

    if (mkdir(target, 0700) < 0) {
        perror("create native VFAT mountpoint");
        return 1;
    }
    if (syscall(SYS_statfs, target, &underlying) < 0) {
        perror("statfs on uncovered native VFAT mountpoint");
        failed = 1;
        goto remove_target;
    }
    if (syscall(SYS_mount, device, target, "vfat", MS_RDONLY, NULL) < 0) {
        fprintf(stderr, "FAIL: mount native readonly VFAT fixture %s: %s\n",
                device, strerror(errno));
        failed = 1;
        goto remove_target;
    }
    if (syscall(SYS_statfs, target, &mounted) < 0) {
        perror("statfs on native VFAT");
        failed = 1;
    } else if (mounted.f_type != MSDOS_SUPER_MAGIC) {
        fprintf(stderr, "FAIL: native VFAT statfs magic=%#lx, expected %#x\n",
                (unsigned long)mounted.f_type, MSDOS_SUPER_MAGIC);
        failed = 1;
    }

    int fd = syscall(SYS_openat, AT_FDCWD, payload, O_RDONLY, 0);
    if (fd < 0) {
        perror("open native VFAT fixture payload");
        failed = 1;
    } else {
        ssize_t size = syscall(SYS_read, fd, contents, sizeof(contents));
        if (size != (ssize_t)(sizeof(expected) - 1)
            || memcmp(contents, expected, sizeof(expected) - 1) != 0) {
            fprintf(stderr, "FAIL: native VFAT fixture payload mismatch (read %zd bytes)\n", size);
            failed = 1;
        }
        close(fd);
    }

    fd = syscall(SYS_openat, AT_FDCWD, new_file, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd >= 0 || errno != EROFS) {
        fprintf(stderr, "FAIL: native readonly VFAT create returned %d (errno=%d), expected EROFS\n",
                fd, fd < 0 ? errno : 0);
        if (fd >= 0) close(fd);
        failed = 1;
    }
    if (syscall(SYS_umount2, target, 0) < 0) {
        perror("unmount native readonly VFAT");
        return 1;
    }
    if (syscall(SYS_statfs, target, &mounted) < 0) {
        perror("statfs after native VFAT unmount");
        failed = 1;
    } else if (mounted.f_type != underlying.f_type) {
        fprintf(stderr, "FAIL: native VFAT unmount did not restore the underlying filesystem\n");
        failed = 1;
    }
    fd = syscall(SYS_openat, AT_FDCWD, payload, O_RDONLY, 0);
    if (fd >= 0 || errno != ENOENT) {
        fprintf(stderr, "FAIL: native VFAT payload lookup after unmount returned %d (errno=%d), expected ENOENT\n",
                fd, fd < 0 ? errno : 0);
        if (fd >= 0) close(fd);
        failed = 1;
    }

remove_target:
    if (rmdir(target) < 0) {
        perror("remove native VFAT mountpoint");
        failed = 1;
    }
    if (!failed) puts("NATIVE_READONLY_VFAT_MOUNT_PASSED");
    return failed;
}

static int verify_device_mount_permissions(void)
{
    char dir[PATH_MAX], node[PATH_MAX + sizeof("/zero")];
    char disk_view[PATH_MAX], disk_dir[PATH_MAX + sizeof("/remount-ext4-XXXXXX")];
    char disk_node[sizeof(disk_dir) + sizeof("/null")];
    int failed = 1, made_dir = 0, mounted = 0, made_disk_dir = 0, made_disk_node = 0;
    int made_disk_view = 0, bound_root = 0;
    int fd = -1;
    unsigned char value = 1;
    if (test_workspace_path(dir, sizeof(dir), "device-mount") != 0 ||
        !(made_dir = mkdir(dir, 0700) == 0) ||
        !(mounted = mount("tmpfs", dir, "tmpfs", 0, NULL) == 0)) {
        perror("create device tmpfs mount");
        goto cleanup;
    }
    snprintf(node, sizeof(node), "%s/zero", dir);
    if (mknod(node, S_IFCHR | 0600, makedev(1, 5)) != 0) {
        perror("create tmpfs device inode");
        goto cleanup;
    }

    /* The workspace is tmpfs. Use a nonrecursive view of the actual ext4
     * root so the disk inode stays on that filesystem, with a workspace path. */
    if (test_workspace_path(disk_view, sizeof(disk_view), "device-ext4-view") != 0 ||
        !(made_disk_view = mkdir(disk_view, 0700) == 0) ||
        !(bound_root = mount("/", disk_view, NULL, MS_BIND, NULL) == 0)) {
        perror("prepare workspace view of ext4 root");
        goto cleanup;
    }
    snprintf(disk_dir, sizeof(disk_dir), "%s/remount-ext4-XXXXXX", disk_view);
    if (!(made_disk_dir = mkdtemp(disk_dir) != NULL)) {
        perror("create ext4 fixture directory");
        goto cleanup;
    }
    snprintf(disk_node, sizeof(disk_node), "%s/null", disk_dir);
    if (!(made_disk_node = syscall(SYS_mknodat, AT_FDCWD, disk_node, S_IFCHR | 0600,
                (1ULL << 32) | makedev(1, 3)) == 0)) {
        perror("create ext4 device inode");
        goto cleanup;
    }

    struct stat st, disk;
    fd = open(disk_node, O_RDWR | O_CLOEXEC);
    if (fd < 0 || fstat(fd, &st) != 0 || stat("/", &disk) != 0 ||
        st.st_dev != disk.st_dev || st.st_rdev != makedev(1, 3) ||
        read(fd, &value, 1) != 0 || write(fd, &value, 1) != 1) {
        perror("use ext4 device inode for /dev/null");
        goto cleanup;
    }
    int closed = close(fd);
    fd = -1;
    if (closed != 0) {
        perror("close ext4 device inode");
        goto cleanup;
    }

    if (chmod(dir, 0777) != 0) {
        perror("make tmpfs directory writable for the unprivileged check");
        goto cleanup;
    }
    pid_t child = fork();
    if (child == 0) {
        if (chdir(dir) != 0 || setuid(65534) != 0) _exit(2);
        errno = 0;
        int rc = mknod("denied", S_IFCHR | 0600, makedev(1, 3));
        _exit(rc == -1 && errno == EPERM ? 0 : 1);
    }
    int status;
    pid_t waited = -1;
    if (child > 0) {
        do {
            waited = waitpid(child, &status, 0);
        } while (waited < 0 && errno == EINTR);
    }
    if (child < 0 || waited != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: mknod without CAP_MKNOD must return EPERM\n");
        goto cleanup;
    }

    if (mount(NULL, dir, NULL, MS_REMOUNT | MS_RDONLY, NULL) != 0) {
        perror("remount tmpfs read-only");
        goto cleanup;
    }
    fd = open(node, O_RDWR | O_TRUNC | O_CLOEXEC);
    if (fd < 0 || read(fd, &value, 1) != 1 || value != 0 ||
        write(fd, &value, 1) != 1) {
        perror("use tmpfs device inode on a read-only mount");
        goto cleanup;
    }
    closed = close(fd);
    fd = -1;
    if (closed != 0) {
        perror("close tmpfs device inode");
        goto cleanup;
    }

    if (mount(NULL, dir, NULL, MS_REMOUNT | MS_NODEV, NULL) != 0) {
        perror("remount tmpfs with nodev");
        goto cleanup;
    }
    errno = 0;
    fd = open(node, O_RDONLY | O_CLOEXEC);
    if (fd != -1 || errno != EACCES) {
        fprintf(stderr, "FAIL: nodev device access errno=%d, expected EACCES\n", errno);
        goto cleanup;
    }

    fd = open(node, O_PATH | O_CLOEXEC);
    if (fd < 0 || fstat(fd, &st) != 0 || !S_ISCHR(st.st_mode) ||
        st.st_rdev != makedev(1, 5)) {
        perror("stat device inode via O_PATH on a nodev mount");
        goto cleanup;
    }
    failed = 0;
cleanup:
    if (fd >= 0) release(close(fd), "close fixture device fd", &failed);
    if (made_disk_node) release(unlink(disk_node), "remove ext4 device inode", &failed);
    if (made_disk_dir) release(rmdir(disk_dir), "remove ext4 fixture directory", &failed);
    if (bound_root) release(umount(disk_view), "unmount ext4 root view", &failed);
    if (made_disk_view) release(rmdir(disk_view), "remove ext4 root mountpoint", &failed);
    if (mounted) release(umount(dir), "unmount device test tmpfs and discard its inodes", &failed);
    if (made_dir) release(rmdir(dir), "remove device mountpoint", &failed);
    return failed;
}

static int check_tmp_nosuid_mountinfo(void)
{
    /* Remount /tmp with nosuid */
    if (remount_tmp(MS_NOSUID) < 0) {
        perror("remount /tmp nosuid");
        return 1;
    }

    /* Read /proc/self/mountinfo and check /tmp entry has nosuid */
    FILE *f = fopen("/proc/self/mountinfo", "r");
    if (!f) {
        fprintf(stderr, "FAIL: cannot open /proc/self/mountinfo\n");
        return 1;
    }

    char buf[BUF_SIZE];
    size_t n = fread(buf, 1, sizeof(buf) - 1, f);
    if (fclose(f) != 0) {
        perror("close /proc/self/mountinfo");
        return 1;
    }
    buf[n] = '\0';

    /* Find the /tmp line */
    char *saveptr = NULL;
    char *line = strtok_r(buf, "\n", &saveptr);
    int found = 0;

    while (line) {
        long mount_id, parent_id;
        int major, minor;
        char root[256], mount_point[256], options[256];
        char optional[256], fstype[64], source[64], super_opts[256];

        int fields = sscanf(line, "%ld %ld %d:%d %255s %255s %255s %255s - %63s %63s %255s",
                            &mount_id, &parent_id, &major, &minor,
                            root, mount_point, options, optional,
                            fstype, source, super_opts);

        if (fields >= 7 && strcmp(mount_point, "/tmp") == 0) {
            found = 1;
            if (strstr(options, "nosuid") == NULL) {
                fprintf(stderr, "FAIL: /tmp options='%s' missing nosuid\n", options);
                return 1;
            }
            break;
        }

        line = strtok_r(NULL, "\n", &saveptr);
    }

    if (!found) {
        fprintf(stderr, "FAIL: /tmp not found in mountinfo\n");
        return 1;
    }

    return 0;
}

int test_bind_inheritance(void);

int test_namespace_owner_propagation(void);

int test_tmpfs_ownership(void);

int main(int argc, char **argv)
{
    TEST_START("test-remount-flags");
    if (argc == 2 && (strcmp(argv[1], "--readonly-root") == 0
                     || strcmp(argv[1], "--physical-readonly-root") == 0)) {
        int physically_readonly = strcmp(argv[1], "--physical-readonly-root") == 0;
        /* This profile runs the executable as PID 1 on the actual boot
         * root, before a runner workspace or further cases exist. */
        if (verify_automounted_partition_identity() != 0) return 1;
        int root_readonly;
        if (read_superblock_readonly("/", &root_readonly) != 0) {
            perror("save boot root superblock policy");
            return 1;
        }
        int created = 0;
        int failed = verify_readonly_promotion("/", "/remount-payload", physically_readonly, &created);
        if (created)
            remove_promotion_payload("/", "/remount-payload", &failed);
        release(restore_superblock("/", root_readonly), "restore boot root superblock policy", &failed);
        if (__cleanup_failure) return STARRY_TEST_STATUS_CLEANUP_FAILED;
        if (failed) return 1;
        /* Match the normal runner's optional instrumented-kernel handshake. */
        int coverage = (int)syscall(SYS_openat, AT_FDCWD, "/proc/starry-test-coverage", O_WRONLY, 0);
        if (coverage >= 0) {
            if (syscall(SYS_write, coverage, "1", 1) != 1) {
                perror("export root mount coverage");
                CHECK_CLEANUP(close(coverage) == 0, "close root mount coverage");
                return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : STARRY_TEST_STATUS_FAIL;
            }
            CHECK_CLEANUP(close(coverage) == 0, "close root mount coverage");
            if (__cleanup_failure) return STARRY_TEST_STATUS_CLEANUP_FAILED;
        } else if (errno != ENOENT) {
            perror("open root mount coverage control");
            return 1;
        }
        puts(physically_readonly ? "PHYSICAL_READONLY_ROOT_PASSED" : "READONLY_ROOT_PROMOTION_PASSED");
        fflush(stdout);
        /* The runner terminates QEMU on the success marker. PID 1 must not
         * exit and turn a successful check into an unrelated init panic. */
        for (;;) pause();
    }

    /* Own a mount namespace for the real root and /tmp flags. On either outcome,
     * release fixture descriptors and mounts before removing their paths, and
     * restore shared superblock state before discarding namespace-local flags. */
    if (unshare(CLONE_NEWNS) != 0 ||
        mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) {
        perror("isolate remount checks");
        return 1;
    }
    int tmp_readonly;
    if (read_superblock_readonly("/tmp", &tmp_readonly) != 0) {
        perror("save /tmp superblock policy");
        return 1;
    }
    const char *workspace = getenv("STARRY_TEST_TMPDIR");
    if (!workspace || workspace[0] != '/' || chdir(workspace) != 0) {
        perror("enter private remount workspace");
        return 1;
    }
    int failed = verify_physical_readonly_mount() != 0
        || verify_native_readonly_vfat() != 0
        || verify_native_superblock_policy() != 0
        || verify_writable_backend_promotion() != 0
        || verify_remount_readonly_transition() != 0
        || verify_remount_atime_preservation() != 0
        || verify_device_mount_permissions() != 0
        || test_bind_inheritance() != 0
        || test_namespace_owner_propagation() != 0
        || test_tmpfs_ownership() != 0
        || check_tmp_nosuid_mountinfo() != 0;
    release(restore_superblock("/tmp", tmp_readonly), "restore /tmp superblock policy", &failed);
    if (!failed) puts("TEST_REMOUNT_FLAGS_PASSED");
    return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : failed;
}
