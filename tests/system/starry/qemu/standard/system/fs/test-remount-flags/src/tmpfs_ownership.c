#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include "test_framework.h"
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int shared_tmpfs_file(const char *directory) {
    char path[128];
    snprintf(path, sizeof(path), "%s/starry-shared-%ld", directory, (long)getpid());
    int fd = syscall(SYS_openat, AT_FDCWD, path,
                     O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    if (fd < 0) {
        fprintf(stderr, "shared tmpfs create %s: %s\n", path, strerror(errno));
        return 1;
    }
    const char value[] = "shared tmpfs";
    char contents[sizeof(value)];
    struct stat metadata = {0};
    int failed = syscall(SYS_write, fd, value, sizeof(value)) != (ssize_t)sizeof(value)
        || syscall(SYS_lseek, fd, 0, SEEK_SET) != 0
        || syscall(SYS_read, fd, contents, sizeof(contents)) != (ssize_t)sizeof(contents)
        || memcmp(contents, value, sizeof(value)) != 0
        || fstat(fd, &metadata) != 0
        || metadata.st_uid != 1000 || metadata.st_gid != 1000;
    if (failed)
        fprintf(stderr, "shared tmpfs file contents/owner %s: %s\n", path, strerror(errno));
    int closed = syscall(SYS_close, fd);
    int removed = syscall(SYS_unlinkat, AT_FDCWD, path, 0);
    if (closed != 0 || removed != 0)
        failed = 1;
    return failed;
}

static void check_bootstrap_shared_tmpfs(void) {
    const char *directories[] = {"/dev/shm", "/tmp"};
    for (size_t i = 0; i < sizeof(directories) / sizeof(directories[0]); ++i) {
        struct stat metadata = {0};
        int result = stat(directories[i], &metadata);
        CHECK_RET(result, 0, "stat bootstrap shared tmpfs root");
        if (result == 0) {
            CHECK(metadata.st_uid == 0 && metadata.st_gid == 0 &&
                  (metadata.st_mode & 07777) == 01777,
                  "bootstrap shared tmpfs root is 0:0 mode 01777");
        }
    }

    pid_t child = fork();
    CHECK(child >= 0, "fork an ordinary shared-memory file user");
    if (child == 0) {
        if (syscall(SYS_setresgid, 1000, 1000, 1000) != 0 ||
            syscall(SYS_setresuid, 1000, 1000, 1000) != 0)
            _exit(2);
        for (size_t i = 0; i < sizeof(directories) / sizeof(directories[0]); ++i)
            if (shared_tmpfs_file(directories[i]) != 0)
                _exit(3 + (int)i);
        _exit(0);
    }
    if (child > 0) {
        int status = 0;
        pid_t waited = waitpid(child, &status, 0);
        CHECK_RET(waited, child, "wait for ordinary shared-memory file user");
        if (waited == child) {
            if (!WIFEXITED(status) || WEXITSTATUS(status) != 0)
                fprintf(stderr, "shared tmpfs child status=%d\n", status);
            CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
                  "bootstrap shared tmpfs permits uid 1000 file creation and I/O");
        }
    }
}

#define FSCONFIG_SET_STRING 1
#define FSCONFIG_CMD_CREATE 6

struct tmpfs_namespace_probe {
    int inherited_context;
    int child_context;
    const char *mountpoint;
};

static int write_namespace_map(const char *path, const char *mapping) {
    int fd = syscall(SYS_openat, AT_FDCWD, path, O_WRONLY | O_CLOEXEC, 0);
    if (fd < 0)
        return -1;
    size_t size = strlen(mapping);
    long written = syscall(SYS_write, fd, mapping, size);
    int closed = syscall(SYS_close, fd);
    return written == (long)size && closed == 0 ? 0 : -1;
}

static int check_local_mount_lifecycle(struct tmpfs_namespace_probe *probe) {
    /* Configuring an inherited context does not confer its creator's authority. */
    errno = 0;
    if (syscall(SYS_fsconfig, probe->inherited_context, FSCONFIG_CMD_CREATE,
                NULL, NULL, 0) != -1 || errno != EPERM)
        return 20;
    if (write_namespace_map("/proc/self/uid_map", "0 0 1\n") != 0 ||
        write_namespace_map("/proc/self/setgroups", "deny\n") != 0 ||
        write_namespace_map("/proc/self/gid_map", "0 0 1\n") != 0)
        return 21;
    int fd = syscall(SYS_fsopen, "tmpfs", 0);
    if (fd < 0)
        return 22;
    if (syscall(SYS_fsconfig, fd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) != 0)
        return 23;
    int mountfd = syscall(SYS_fsmount, fd, 0, 0);
    if (mountfd < 0 || syscall(SYS_move_mount, mountfd, "", AT_FDCWD,
                               probe->mountpoint, 4 /* MOVE_MOUNT_F_EMPTY_PATH */) != 0)
        return 24;
    int tree = syscall(SYS_open_tree, AT_FDCWD, probe->mountpoint,
                       1 /* OPEN_TREE_CLONE */);
    if (tree < 0 || syscall(SYS_close, mountfd) != 0 || syscall(SYS_close, fd) != 0 ||
        syscall(SYS_umount2, probe->mountpoint, 0) != 0 ||
        syscall(SYS_move_mount, tree, "", AT_FDCWD, probe->mountpoint, 4) != 0 ||
        syscall(SYS_close, tree) != 0 || syscall(SYS_umount2, probe->mountpoint, 0) != 0)
        return 25;
    if (syscall(SYS_mount, "tmpfs", probe->mountpoint, "tmpfs", 0, NULL) != 0 ||
        syscall(SYS_umount2, probe->mountpoint, 0) != 0)
        return 26;
    return 0;
}

static int check_tmpfs_child_options(void *argument) {
    struct tmpfs_namespace_probe *probe = argument;
    /* fsopen requires authority in the caller's mount namespace. */
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) != 0)
        return 1;
    int local = syscall(SYS_fsopen, "tmpfs", 0);
    if (local < 0)
        return 2;
    /* Publish the child context into a known slot of the shared fd table. */
    if (dup2(local, probe->child_context) != probe->child_context) {
        close(local);
        return 7;
    }
    close(local);
    local = probe->child_context;
    const char *keys[] = {"uid", "gid"};
    for (size_t i = 0; i < 2; ++i) {
        errno = 0;
        if (syscall(SYS_fsconfig, local, FSCONFIG_SET_STRING, keys[i], "1", 0) != -1 ||
            errno != EINVAL)
            return 3 + (int)i;
        /* A valid creator namespace does not bypass caller-ID translation. */
        errno = 0;
        if (syscall(SYS_fsconfig, probe->inherited_context, FSCONFIG_SET_STRING,
                    keys[i], "1", 0) != -1 || errno != EINVAL)
            return 5 + (int)i;
        char options[32];
        snprintf(options, sizeof(options), "%s=1", keys[i]);
        errno = 0;
        if (syscall(SYS_mount, "tmpfs", probe->mountpoint, "tmpfs", 0, options) != -1 ||
            errno != EINVAL)
            return 8 + (int)i;
    }
    return check_local_mount_lifecycle(probe);
}

static void check_tmpfs_namespace_options(const char *mountpoint) {
    int initial = syscall(SYS_fsopen, "tmpfs", 0);
    CHECK(initial >= 0, "create context before entering child user namespace");
    if (initial < 0)
        return;
    int child_context = dup(initial);
    const size_t stack_size = 1024 * 1024;
    char *stack = malloc(stack_size);
    CHECK(child_context >= 0 && stack != NULL, "prepare shared tmpfs namespace probe");
    if (child_context < 0 || stack == NULL) {
        if (child_context >= 0) close(child_context);
        free(stack);
        close(initial);
        return;
    }
    struct tmpfs_namespace_probe probe = {initial, child_context, mountpoint};
    pid_t child = clone(check_tmpfs_child_options, stack + stack_size,
                        CLONE_FILES | SIGCHLD, &probe);
    CHECK(child >= 0, "clone tmpfs option namespace observer with shared descriptors");
    if (child > 0) {
        int status = 0;
        pid_t waited = waitpid(child, &status, 0);
        CHECK_RET(waited, child, "wait for tmpfs namespace option checks");
        int child_ok = waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 0;
        if (!child_ok)
            fprintf(stderr, "tmpfs namespace option wait/status=%d/%d\n", waited, status);
        CHECK(child_ok, "tmpfs option IDs are interpreted in the current caller namespace");
        if (child_ok) {
            /* The caller can represent ID 1; the captured creator namespace cannot. */
            CHECK_ERR(syscall(SYS_fsconfig, child_context, FSCONFIG_SET_STRING,
                                "uid", "1", 0), EINVAL,
                        "tmpfs uid must be representable in the context creator namespace");
            CHECK_ERR(syscall(SYS_fsconfig, child_context, FSCONFIG_SET_STRING,
                                "gid", "1", 0), EINVAL,
                        "tmpfs gid must be representable in the context creator namespace");
        }
    }
    close(child_context);
    close(initial);
    free(stack);
}

static void check_tmpfs_defaults(const char *mountpoint) {
    struct stat st = {0};
    uid_t old_uid = syscall(SYS_setfsuid, -1);
    gid_t old_gid = syscall(SYS_setfsgid, -1);
    syscall(SYS_setfsgid, 127);
    syscall(SYS_setfsuid, 120);
    int mounted = syscall(SYS_mount, "tmpfs", mountpoint, "tmpfs", 0, NULL) == 0;
    CHECK(mounted, "mount tmpfs without root options");
    int context = syscall(SYS_fsopen, "tmpfs", 0);
    CHECK(context >= 0, "open tmpfs with nonzero filesystem credentials");
    syscall(SYS_setfsuid, old_uid);
    syscall(SYS_setfsgid, old_gid);
    if (mounted) {
        CHECK_RET(stat(mountpoint, &st), 0, "stat default tmpfs root");
        CHECK(st.st_uid == 120 && st.st_gid == 127 && (st.st_mode & 07777) == 01777,
              "mount default root uses caller fsuid/fsgid and mode 01777");
        CHECK_RET(umount(mountpoint), 0, "unmount default tmpfs");
    }
    if (context >= 0) {
        CHECK_RET(syscall(SYS_fsconfig, context, FSCONFIG_CMD_CREATE, NULL, NULL, 0), 0,
                  "create tmpfs after caller filesystem credentials changed");
        int mfd = syscall(SYS_fsmount, context, 0, 0);
        CHECK(mfd >= 0, "mount default tmpfs from context");
        if (mfd >= 0) {
            CHECK_RET(fstat(mfd, &st), 0, "stat default detached tmpfs root");
            CHECK(st.st_uid == 120 && st.st_gid == 127 && (st.st_mode & 07777) == 01777,
                  "fsopen captures default owner independently of later credentials");
            close(mfd);
        }
        close(context);
    }
    char missing[256];
    snprintf(missing, sizeof(missing), "%s/missing", mountpoint);
    errno = 0;
    CHECK(syscall(SYS_mount, "tmpfs", missing, "tmpfs", 0, "uid=bad") == -1 && errno == ENOENT,
          "mount resolves a missing target before parsing root options");
    CHECK_ERR(syscall(SYS_mount, "tmpfs", missing, "tmpfs", 0, (void *)1), EFAULT,
                "mount copies option bytes before resolving the target path");
}

static void check_tmpfs_root(const char *mountpoint) {
    struct stat st = {0};
    const char *options = "mode=0700,uid=120,gid=127,size=1M,nr_inodes=256";
    int result = mount("tmpfs", mountpoint, "tmpfs", MS_NOSUID | MS_NODEV, options);
    CHECK_RET(result, 0, "mount tmpfs with a per-user root directory");
    if (result == 0) {
        CHECK_RET(stat(mountpoint, &st), 0, "stat the mounted tmpfs root");
        CHECK(st.st_uid == 120 && st.st_gid == 127 && (st.st_mode & 07777) == 0700,
              "mount(2) applies tmpfs root mode, uid, and gid");
        CHECK_RET(umount(mountpoint), 0, "unmount the per-user tmpfs");
    }

    const struct {
        const char *uid;
        const char *gid;
        uid_t expected_uid;
        gid_t expected_gid;
    } owners[] = {
        {"+0x78", "0177\n", 120, 127},
        {"4294967294", "4294967294", 4294967294U, 4294967294U},
    };
    for (size_t owner = 0; owner < sizeof(owners) / sizeof(owners[0]); ++owner) {
        int fsfd = syscall(SYS_fsopen, "tmpfs", 0);
        CHECK(fsfd >= 0, "open a tmpfs filesystem context");
        if (fsfd < 0)
            continue;
        if (owner == 0) {
            const struct { const char *key; const char *value; } invalid[] = {
                {"uid", "4294967295"}, {"gid", "4294967296"},
                {"uid", "08"}, {"gid", "++1"}, {"uid", " 1"}, {"gid", "-1"},
            };
            for (size_t i = 0; i < sizeof(invalid) / sizeof(invalid[0]); ++i) {
                char message[128];
                snprintf(message, sizeof(message), "reject invalid tmpfs %s=%s",
                         invalid[i].key, invalid[i].value);
                CHECK_ERR(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING,
                                    invalid[i].key, invalid[i].value, 0), EINVAL, message);
            }
        }
        CHECK_RET(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, "mode", "0700", 0), 0,
                  "configure the tmpfs root mode");
        CHECK_RET(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, "uid", owners[owner].uid, 0), 0,
                  "configure the tmpfs root uid");
        CHECK_RET(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_STRING, "gid", owners[owner].gid, 0), 0,
                  "configure the tmpfs root gid");
        CHECK_RET(syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0), 0,
                  "create the configured tmpfs");
        int mfd = syscall(SYS_fsmount, fsfd, 0, 0);
        CHECK(mfd >= 0, "get the detached tmpfs mount");
        if (mfd >= 0) {
            memset(&st, 0, sizeof(st));
            CHECK_RET(fstat(mfd, &st), 0, "stat the detached tmpfs root");
            CHECK(st.st_uid == owners[owner].expected_uid &&
                  st.st_gid == owners[owner].expected_gid && (st.st_mode & 07777) == 0700,
                  "new mount API applies parsed tmpfs IDs through the valid u32 boundary");
            close(mfd);
        }
        close(fsfd);
    }

}


int test_tmpfs_ownership(void)
{
    TEST_START("test tmpfs ownership");
    check_bootstrap_shared_tmpfs();
    char dir[] = "/tmp/vfs-owner-test-XXXXXX";
    if (!mkdtemp(dir)) return 1;
    check_tmpfs_defaults(dir);
    check_tmpfs_namespace_options(dir);
    check_tmpfs_root(dir);
    CHECK_CLEANUP(rmdir(dir) == 0, "remove tmpfs fixture");
    TEST_DONE();
}
