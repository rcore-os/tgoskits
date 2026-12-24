#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_pivot_root
#define SYS_pivot_root __NR_pivot_root
#endif

#ifndef SYS_openat2
#define SYS_openat2 437
#endif
#ifndef RESOLVE_BENEATH
#define RESOLVE_BENEATH 0x08ULL
#endif
#ifndef RESOLVE_NO_XDEV
#define RESOLVE_NO_XDEV 0x01ULL
#endif

#ifndef STATX_MNT_ID
#define STATX_MNT_ID 0x00001000U
#endif
#ifndef STATX_ATTR_MOUNT_ROOT
#define STATX_ATTR_MOUNT_ROOT 0x00002000ULL
#endif
#define STARRY_TMPFS_MAGIC 0x01021994UL

/* Keep the raw Linux statx ABI used by bugfix-ext4-symlink-60-byte-target:
 * older guest libc headers may not expose stx_mnt_id. Leave the full
 * syscall output space for fields after stx_mnt_id even though we do not read them. */
struct statx_timestamp_abi {
    int64_t tv_sec;
    uint32_t tv_nsec;
    int32_t reserved;
};

struct statx_abi {
    uint32_t stx_mask;
    uint32_t stx_blksize;
    uint64_t stx_attributes;
    uint32_t stx_nlink;
    uint32_t stx_uid;
    uint32_t stx_gid;
    uint16_t stx_mode;
    uint16_t pad0;
    uint64_t stx_ino;
    uint64_t stx_size;
    uint64_t stx_blocks;
    uint64_t stx_attributes_mask;
    struct statx_timestamp_abi stx_atime;
    struct statx_timestamp_abi stx_btime;
    struct statx_timestamp_abi stx_ctime;
    struct statx_timestamp_abi stx_mtime;
    uint32_t stx_rdev_major;
    uint32_t stx_rdev_minor;
    uint32_t stx_dev_major;
    uint32_t stx_dev_minor;
    uint64_t stx_mnt_id;
    uint64_t spare[13];
};

_Static_assert(sizeof(struct statx_timestamp_abi) == 0x10, "statx timestamp ABI size");
_Static_assert(sizeof(struct statx_abi) == 0x100, "statx ABI size");
_Static_assert(offsetof(struct statx_abi, stx_mask) == 0x00, "statx result mask ABI offset");
_Static_assert(offsetof(struct statx_abi, stx_attributes) == 0x08, "statx attributes ABI offset");
_Static_assert(offsetof(struct statx_abi, stx_ino) == 0x20, "statx inode ABI offset");
_Static_assert(offsetof(struct statx_abi, stx_attributes_mask) == 0x38,
               "statx attributes mask ABI offset");
_Static_assert(offsetof(struct statx_abi, stx_mnt_id) == 0x90, "statx mount ID ABI offset");

static void release(long result, const char *operation, int *failed)
{
    CHECK_CLEANUP(result == 0, operation);
    if (result != 0)
        *failed = 1;
}

static long pivot_root_call(const char *new_root, const char *put_old) {
    return syscall(SYS_pivot_root, new_root, put_old);
}

static int verify_regular_directory_is_rejected(const char *directory)
{
    if (chdir(directory) != 0) {
        perror("child: enter ordinary directory");
        return 1;
    }
    long result = pivot_root_call(".", "old");
    int rejected = result < 0 && errno == EINVAL;
    if (!rejected) {
        fprintf(stderr, "child: FAIL regular directory pivot errno=%d\n", errno);
        if (result == 0)
            CHECK_CLEANUP(umount2("/old", MNT_DETACH) == 0, "detach unexpectedly pivoted old root");
    }
    int failed = !rejected;
    release(chdir("/"), "leave ordinary pivot directory", &failed);
    return failed;
}

static int mountinfo_entry_count(void) {
    FILE *mountinfo = fopen("/proc/self/mountinfo", "r");
    if (!mountinfo) {
        perror("child: open /proc/self/mountinfo");
        return -1;
    }
    char line[1024];
    int count = 0;
    while (fgets(line, sizeof(line), mountinfo)) {
        count++;
    }
    if (fclose(mountinfo) != 0) return -1;
    return count;
}

/* After pivot_root(".", "."), the old root covers the caller's cwd.
 * umount2 must descend to the top mount even when the path ends in ".". */
static int verify_umount_follows_stacked_mount(void) {
    char directory[PATH_MAX];
    if (test_workspace_path(directory, sizeof(directory), "pivot-stack.XXXXXX") != 0 ||
        mkdtemp(directory) == NULL) {
        perror("child: prepare stacked mountpoint");
        return 1;
    }
    int failed = 1, mounted = 0;
    char marker[sizeof(directory) + sizeof("/top")];
    snprintf(marker, sizeof(marker), "%s/top", directory);
    if (chdir(directory) != 0 ||
        syscall(SYS_mount, "tmpfs", directory, "tmpfs", 0, NULL) < 0) {
        perror("child: mount tmpfs over cwd");
        goto cleanup;
    }
    mounted = 1;
    int fd = open(marker, O_CREAT | O_EXCL | O_WRONLY, 0600);
    if (fd < 0) {
        perror("child: create marker on covering mount");
        goto cleanup;
    }
    CHECK_CLEANUP(close(fd) == 0, "close stacked mount marker");
    if (__cleanup_failure)
        goto cleanup;
    if (syscall(SYS_umount2, ".", MNT_DETACH) < 0) {
        perror("child: detach mount covering cwd");
        goto cleanup;
    }
    mounted = 0;
    if (access(marker, F_OK) == 0 || errno != ENOENT) {
        fprintf(stderr, "child: covering mount still visible after umount2(.)\n");
        goto cleanup;
    }
    failed = 0;
cleanup:
    release(chdir("/"), "child: leave stacked mountpoint", &failed);
    if (mounted)
        release(umount(directory), "child: unmount remaining tmpfs", &failed);
    release(rmdir(directory), "child: remove uncovered mountpoint", &failed);
    return failed;
}

static int stat_mount_identity(int fd, const char *path, struct statx_abi *st) {
    const unsigned int mask = STATX_MNT_ID | STATX_INO;
    int flags = *path ? 0 : AT_EMPTY_PATH;
    if (syscall(SYS_statx, fd, path, flags, mask, st) < 0) {
        perror("child: statx mount identity");
        return 1;
    }
    if ((st->stx_mask & mask) != mask) {
        fprintf(stderr, "child: FAIL statx did not report mount ID and inode\n");
        return 1;
    }
    return 0;
}

static int verify_relative_link_create(const char *directory) {
    /* Reuse the verified tmpfs root and its temporary directory. */
    char alias[64], requested[80], installed[80], data[4];
    snprintf(alias, sizeof(alias), "%s-link", directory);
    snprintf(requested, sizeof(requested), "./%s/linked", alias + 1);
    snprintf(installed, sizeof(installed), "%s/linked", directory);

    int root = open("/", O_PATH | O_DIRECTORY);
    if (root < 0) {
        perror("child: open pivoted root for relative create");
        return 1;
    }
    if (symlink(directory + 1, alias) < 0) {
        perror("child: create ordinary relative symlink");
        CHECK_CLEANUP(close(root) == 0, "close pivoted root");
        return 1;
    }
    struct {
        uint64_t flags, mode, resolve;
    } how = {O_CREAT | O_EXCL | O_RDWR | O_NOFOLLOW, 0600, RESOLVE_BENEATH | RESOLVE_NO_XDEV};
    int created = (int)syscall(SYS_openat2, root, requested, &how, sizeof(how));
    int reopened = -1, failed = 1;
    if (created < 0) {
        perror("child: openat2 through ordinary relative symlink");
    } else if (write(created, "link", sizeof(data)) != (ssize_t)sizeof(data)) {
        perror("child: write relative create payload");
    } else {
        reopened = open(installed, O_RDONLY | O_NOFOLLOW);
        if (reopened < 0 || read(reopened, data, sizeof(data)) != (ssize_t)sizeof(data) ||
            memcmp(data, "link", sizeof(data)) != 0) {
            fprintf(stderr, "child: FAIL read back relative create via its resolved directory\n");
        } else {
            how.flags = O_CREAT | O_TRUNC | O_RDWR | O_NOFOLLOW;
            int truncated = (int)syscall(SYS_openat2, root, requested, &how, sizeof(how));
            struct stat held, selected;
            if (truncated < 0 || fstat(reopened, &held) < 0 || fstat(truncated, &selected) < 0 ||
                held.st_dev != selected.st_dev || held.st_ino != selected.st_ino ||
                held.st_size != 0 || selected.st_size != 0) {
                fprintf(stderr, "child: FAIL truncate the existing selected file\n");
            } else {
                failed = 0;
            }
            if (truncated >= 0) release(close(truncated), "close truncated pivoted file", &failed);
        }
    }
    if (reopened >= 0) release(close(reopened), "close reopened linked file", &failed);
    if (created >= 0) {
        release(close(created), "close relative create file", &failed);
        release(unlink(installed), "unlink installed relative file", &failed);
    }
    release(unlink(alias), "unlink relative pivot alias", &failed);
    release(close(root), "close pivoted root", &failed);
    return failed;
}

static int verify_multicomponent_create(const struct statx_abi *bound_root) {
    struct statfs filesystem;
    if (statfs("/", &filesystem) < 0) {
        perror("child: statfs pivoted root");
        return 1;
    }
    if ((unsigned long)filesystem.f_type != STARRY_TMPFS_MAGIC) {
        fprintf(stderr, "child: FAIL pivoted root is not backed by tmpfs\n");
        return 1;
    }

    struct statx_abi root = {0};
    if (stat_mount_identity(AT_FDCWD, "/", &root) != 0) {
        return 1;
    }
    if (!(root.stx_attributes_mask & STATX_ATTR_MOUNT_ROOT) ||
        !(root.stx_attributes & STATX_ATTR_MOUNT_ROOT) ||
        root.stx_mnt_id != bound_root->stx_mnt_id || root.stx_ino != bound_root->stx_ino) {
        fprintf(stderr, "child: FAIL / is not the pivoted bind mount root\n");
        return 1;
    }

    char directory[] = "/pivot-open.XXXXXX";
    if (mkdtemp(directory) == NULL) {
        perror("child: prepare multi-component create directory");
        return 1;
    }
    char path[sizeof(directory) + sizeof("/file")];
    snprintf(path, sizeof(path), "%s/file", directory);
    int created = -1, reopened = -1, failed = 1;
    struct stat absent;
    if (lstat(path, &absent) != -1 || errno != ENOENT) {
        fprintf(stderr, "child: FAIL create target was not missing: %s\n", path);
        goto cleanup;
    }

    created = (int)syscall(SYS_openat, AT_FDCWD, path,
                      O_CREAT | O_EXCL | O_RDWR | O_NOFOLLOW, 0600);
    if (created < 0) {
        perror("child: openat multi-component path after pivot");
        goto cleanup;
    }
    const char payload[] = "pivot-open";
    if (write(created, payload, sizeof(payload) - 1) != (ssize_t)(sizeof(payload) - 1)) {
        fprintf(stderr, "child: FAIL write pivoted file\n");
        goto cleanup;
    }
    reopened = open(path, O_RDONLY | O_NOFOLLOW);
    if (reopened < 0) {
        perror("child: reopen pivoted file");
        goto cleanup;
    }
    struct statx_abi first = {0}, second = {0};
    if (stat_mount_identity(created, "", &first) != 0 ||
        stat_mount_identity(reopened, "", &second) != 0) {
        goto cleanup;
    }
    if (first.stx_mnt_id != root.stx_mnt_id ||
        second.stx_mnt_id != first.stx_mnt_id || second.stx_ino != first.stx_ino) {
        fprintf(stderr, "child: FAIL created or reopened object is not on the pivoted mount\n");
        goto cleanup;
    }
    char data[sizeof(payload)];
    if (read(reopened, data, sizeof(data)) != (ssize_t)(sizeof(payload) - 1) ||
        memcmp(data, payload, sizeof(payload) - 1) != 0) {
        fprintf(stderr, "child: FAIL read back pivoted file contents\n");
        goto cleanup;
    }
    failed = verify_relative_link_create(directory);

cleanup:
    if (reopened >= 0)
        release(close(reopened), "child: close reopened pivoted file", &failed);
    if (created >= 0) {
        release(close(created), "child: close created pivoted file", &failed);
        release(unlink(path), "child: unlink created pivoted file", &failed);
    }
    release(rmdir(directory), "child: remove multi-component create directory", &failed);
    return failed;
}

static int child_body(const char *root, const char *ordinary)
{
    if (unshare(CLONE_NEWNS) < 0 || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0) {
        perror("child: isolate pivot mounts");
        return 1;
    }
    if (verify_umount_follows_stacked_mount() != 0 ||
        verify_regular_directory_is_rejected(ordinary) != 0)
        return 1;

    int mount_count_before = mountinfo_entry_count();
    if (mount_count_before < 0)
        return 1;
    if (mount(root, root, NULL, MS_BIND, NULL) < 0) {
        perror("child: self-bind workspace root");
        return 1;
    }
    int failed = 1, pivoted = 0, old_attached = 0;
    int mount_count_after = mountinfo_entry_count();
    if (mount_count_after != mount_count_before + 1) {
        fprintf(stderr, "child: FAIL self-bind mountinfo count %d -> %d\n",
                mount_count_before, mount_count_after);
        goto cleanup;
    }
    /* The self-bind shares its source inode and device, but has its own mount ID. */
    struct statx_abi bound_root = {0};
    if (stat_mount_identity(AT_FDCWD, root, &bound_root) != 0)
        goto cleanup;

    if (chdir(root) < 0 || pivot_root_call(".", "old") < 0) {
        perror("child: pivot_root");
        goto cleanup;
    }
    pivoted = old_attached = 1;

    FILE *verify = fopen("/pivot_marker", "r");
    if (!verify) {
        fprintf(stderr, "child: FAIL /pivot_marker missing after pivot_root\n");
        goto cleanup;
    }
    char line[64];
    int matches = fgets(line, sizeof(line), verify) != NULL &&
                  strstr(line, "PIVOT_ROOT_OK") != NULL;
    if (fclose(verify) != 0) {
        perror("child: close pivot marker");
        goto cleanup;
    }
    if (!matches) {
        fprintf(stderr, "child: FAIL /pivot_marker content mismatch\n");
        goto cleanup;
    }

    if (umount2("/old", MNT_DETACH) < 0) {
        perror("child: umount2 /old");
        goto cleanup;
    }
    old_attached = 0;
    int old_marker = open("/old/pivot_marker", O_RDONLY);
    if (old_marker >= 0) {
        if (close(old_marker) < 0) perror("child: close unexpected old-root descriptor");
        fprintf(stderr, "child: FAIL old root remains traversable\n");
        goto cleanup;
    }
    if (errno != ENOENT && errno != ENOTDIR) {
        fprintf(stderr, "child: FAIL old-root probe errno=%d\n", errno);
        goto cleanup;
    }
    failed = verify_multicomponent_create(&bound_root);

cleanup:
    if (old_attached)
        release(umount2("/old", MNT_DETACH), "child: detach remaining old root", &failed);
    if (!pivoted) {
        release(chdir("/"), "child: leave workspace root", &failed);
        release(umount(root), "child: unmount workspace bind", &failed);
    }
    return failed;
}

int main(void)
{
    TEST_START("test-pivot-root");
    char root[PATH_MAX];
    if (test_workspace_path(root, sizeof(root), "chroot") != 0 ||
        mkdir(root, 0755) != 0) {
        perror("create workspace pivot root");
        return 1;
    }
    char old[sizeof(root) + sizeof("/old")];
    char marker[sizeof(root) + sizeof("/pivot_marker")];
    snprintf(old, sizeof(old), "%s/old", root);
    snprintf(marker, sizeof(marker), "%s/pivot_marker", root);
    char ordinary[PATH_MAX], ordinary_old[PATH_MAX + sizeof("/old")];
    int made_ordinary = 0, made_ordinary_old = 0, failed = 1;
    if (test_workspace_path(ordinary, sizeof(ordinary), "not-a-mount") != 0 ||
        !(made_ordinary = mkdir(ordinary, 0755) == 0)) {
        perror("create ordinary directory");
        goto remove_root;
    }
    snprintf(ordinary_old, sizeof(ordinary_old), "%s/old", ordinary);
    if (!(made_ordinary_old = mkdir(ordinary_old, 0700) == 0)) {
        perror("create ordinary put_old");
        goto remove_root;
    }
    if (mkdir(old, 0700) != 0) {
        perror("create put_old");
        goto remove_root;
    }
    FILE *probe = fopen(marker, "wx");
    if (!probe) {
        perror("create pivot marker");
        goto remove_old;
    }
    int written = fputs("PIVOT_ROOT_OK\n", probe);
    int closed = fclose(probe);
    if (written == EOF || closed != 0) {
        perror("write pivot marker");
        goto remove_marker;
    }

    /* Child owns the mount namespace; reap it before removing the parent's files and directories, even on failure. */
    fflush(stdout);
    pid_t pid = fork();
    if (pid < 0) {
        perror("fork");
        goto remove_marker;
    }
    if (pid == 0) {
        int result = child_body(root, ordinary);
        fflush(stdout);
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : result);
    }

    int status;
    pid_t waited;
    do {
        waited = waitpid(pid, &status, 0);
    } while (waited < 0 && errno == EINTR);
    CHECK_CLEANUP(waited == pid, "reap owned pivot child");
    if (waited != pid) {
        goto remove_marker;
    }
    errno = 0;
    CHECK_CLEANUP(!WIFEXITED(status) || WEXITSTATUS(status) != STARRY_TEST_STATUS_CLEANUP_FAILED,
                  "verify pivot child cleanup");
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: child status=%d\n", status);
        goto remove_marker;
    }
    if (access("/bin/sh", X_OK) < 0) {
        fprintf(stderr,
                "FAIL: pivot_root test changed the grouped runner mount namespace errno=%d\n",
                errno);
        goto remove_marker;
    }
    failed = 0;
remove_marker:
    release(unlink(marker), "remove pivot marker", &failed);
remove_old:
    release(rmdir(old), "remove put_old", &failed);
remove_root:
    if (made_ordinary_old)
        release(rmdir(ordinary_old), "remove ordinary put_old", &failed);
    if (made_ordinary)
        release(rmdir(ordinary), "remove ordinary directory", &failed);
    release(rmdir(root), "remove workspace pivot root", &failed);
    if (!failed && !__cleanup_failure) puts("TEST_PIVOT_ROOT_PASSED");
    return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : failed;
}
