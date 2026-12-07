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

static int switch_user(uid_t uid, gid_t gid) {
    if (setresgid(gid, gid, (gid_t)0) != 0) {
        fprintf(stderr, "setresgid(%u) failed: %s\n", gid, strerror(errno));
        return -1;
    }
    if (setresuid(uid, uid, (uid_t)0) != 0) {
        fprintf(stderr, "setresuid(%u) failed: %s\n", uid, strerror(errno));
        return -1;
    }
    return 0;
}

static int check_owner(const char *path, uid_t expected_uid, gid_t expected_gid) {
    struct stat st;
    if (stat(path, &st) != 0) {
        fprintf(stderr, "stat(%s) failed: %s\n", path, strerror(errno));
        return -1;
    }
    if (st.st_uid != expected_uid) {
        fprintf(stderr, "%s: expected uid=%u got uid=%u\n",
                path, expected_uid, st.st_uid);
        return -1;
    }
    if (st.st_gid != expected_gid) {
        fprintf(stderr, "%s: expected gid=%u got gid=%u\n",
                path, expected_gid, st.st_gid);
        return -1;
    }
    return 0;
}

static int check_owner_fd(int fd, uid_t expected_uid, gid_t expected_gid) {
    struct stat st;
    if (fstat(fd, &st) != 0) {
        fprintf(stderr, "fstat(fd=%d) failed: %s\n", fd, strerror(errno));
        return -1;
    }
    if (st.st_uid != expected_uid) {
        fprintf(stderr, "fd=%d: expected uid=%u got uid=%u\n",
                fd, expected_uid, st.st_uid);
        return -1;
    }
    if (st.st_gid != expected_gid) {
        fprintf(stderr, "fd=%d: expected gid=%u got gid=%u\n",
                fd, expected_gid, st.st_gid);
        return -1;
    }
    return 0;
}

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

int main(void) {
    TEST_START("vfs-ownership");
    check_bootstrap_shared_tmpfs();

    char path_buf[256];
    int fd;
    uid_t test_uid = 70;
    gid_t test_gid = 70;

    /* ── Root-created files on tmpfs ─────────────────────── */
    const char *tmp_dir = "/tmp/vfs-owner-test-XXXXXX";
    char *dir_template = strdup(tmp_dir);
    if (!mkdtemp(dir_template)) {
        perror("mkdtemp");
        return 1;
    }
    check_tmpfs_defaults(dir_template);
    check_tmpfs_namespace_options(dir_template);
    check_tmpfs_root(dir_template);
    CHECK_RET(chmod(dir_template, 0777), 0,
              "make tmpfs ownership test directory writable");

    snprintf(path_buf, sizeof(path_buf), "%s/root_file", dir_template);
    FILE *f = fopen(path_buf, "w");
    CHECK(f != NULL, "create file as root (tmpfs)");
    if (f) fclose(f);
    CHECK_RET(check_owner(path_buf, 0, 0), 0, "root file uid/gid (tmpfs)");

    snprintf(path_buf, sizeof(path_buf), "%s/root_dir", dir_template);
    CHECK_RET(mkdir(path_buf, 0755), 0, "create dir as root (tmpfs)");
    CHECK_RET(check_owner(path_buf, 0, 0), 0, "root dir uid/gid (tmpfs)");

    /* ── Root-created files on ext4 rootfs ───────────────── */
    const char *root_test_dir = "/vfs-owner-ext4-test";
    rmdir(root_test_dir);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_dir", root_test_dir);
    rmdir(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    unlink(path_buf);

    CHECK_RET(mkdir(root_test_dir, 0777), 0, "create ext4 test dir");
    CHECK_RET(chmod(root_test_dir, 0777), 0,
              "make ext4 ownership test directory writable");

    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    fd = open(path_buf, O_CREAT | O_WRONLY, 0644);
    CHECK(fd >= 0, "create file as root (ext4)");
    if (fd >= 0) close(fd);
    CHECK_RET(check_owner(path_buf, 0, 0), 0, "root file uid/gid (ext4)");

    snprintf(path_buf, sizeof(path_buf), "%s/ext4_dir", root_test_dir);
    CHECK_RET(mkdir(path_buf, 0755), 0, "create dir as root (ext4)");
    CHECK_RET(check_owner(path_buf, 0, 0), 0, "root dir uid/gid (ext4)");

    /* ── Non-root (uid=70, gid=70) created files ────────── */
    CHECK_RET(switch_user(test_uid, test_gid), 0, "switch to uid=70");
    CHECK(geteuid() == test_uid, "effective uid is 70");
    CHECK(getegid() == test_gid, "effective gid is 70");

    /* tmpfs */
    snprintf(path_buf, sizeof(path_buf), "%s/postgres_file", dir_template);
    f = fopen(path_buf, "w");
    CHECK(f != NULL, "create file as uid 70 (tmpfs)");
    if (f) fclose(f);
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "uid 70 file owner (tmpfs)");

    snprintf(path_buf, sizeof(path_buf), "%s/postgres_dir", dir_template);
    CHECK_RET(mkdir(path_buf, 0755), 0, "create dir as uid 70 (tmpfs)");
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "uid 70 dir owner (tmpfs)");

    /* ext4 rootfs */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_file", root_test_dir);
    fd = open(path_buf, O_CREAT | O_WRONLY, 0644);
    CHECK(fd >= 0, "create file as uid 70 (ext4)");
    if (fd >= 0) close(fd);
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "uid 70 file owner (ext4)");

    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_dir", root_test_dir);
    CHECK_RET(mkdir(path_buf, 0755), 0, "create dir as uid 70 (ext4)");
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "uid 70 dir owner (ext4)");

    /* ── Ownership persists after switch back to root ───── */
    switch_user(0, 0);
    snprintf(path_buf, sizeof(path_buf), "%s/postgres_file", dir_template);
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "persist: uid 70 tmpfs file still owned by 70");
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_file", root_test_dir);
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "persist: uid 70 ext4 file still owned by 70");

    /* ── chown by root ──────────────────────────────────── */
    /* ext4 file */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    CHECK_RET(chown(path_buf, 100, 200), 0, "root chown ext4 file to 100:200");
    CHECK_RET(check_owner(path_buf, 100, 200), 0,
              "ext4 file ownership changed to 100:200");

    /* ext4 dir */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_dir", root_test_dir);
    CHECK_RET(chown(path_buf, 100, 200), 0, "root chown ext4 dir to 100:200");
    CHECK_RET(check_owner(path_buf, 100, 200), 0,
              "ext4 dir ownership changed to 100:200");

    /* tmpfs file */
    snprintf(path_buf, sizeof(path_buf), "%s/root_file", dir_template);
    CHECK_RET(chown(path_buf, 50, 60), 0, "root chown tmpfs file to 50:60");
    CHECK_RET(check_owner(path_buf, 50, 60), 0,
              "tmpfs file ownership changed to 50:60");

    /* chown back to root */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    CHECK_RET(chown(path_buf, 0, 0), 0, "root chown ext4 file back to 0:0");
    CHECK_RET(check_owner(path_buf, 0, 0), 0,
              "ext4 file ownership restored to 0:0");

    /* ── fchown by root ─────────────────────────────────── */
    snprintf(path_buf, sizeof(path_buf), "%s/fchown_test", dir_template);
    fd = open(path_buf, O_CREAT | O_WRONLY, 0644);
    CHECK(fd >= 0, "create file for fchown test");
    CHECK_RET(fchown(fd, 77, 88), 0, "root fchown to 77:88");
    CHECK_RET(check_owner_fd(fd, 77, 88), 0, "fstat confirms fchown 77:88");
    close(fd);

    /* ── Non-root cannot chown another user's file ──────── */
    switch_user(test_uid, test_gid);
    snprintf(path_buf, sizeof(path_buf), "%s/root_file", dir_template);
    CHECK_ERR(chown(path_buf, 42, 42), EPERM,
              "uid 70 chown root-owned file → EPERM");
    CHECK_RET(check_owner(path_buf, 50, 60), 0,
              "root-owned file unchanged after denied chown");

    /* Non-root cannot give away own file */
    snprintf(path_buf, sizeof(path_buf), "%s/chown_self", dir_template);
    f = fopen(path_buf, "w");
    CHECK(f != NULL, "create self-owned file as uid 70");
    if (f) fclose(f);
    CHECK_ERR(chown(path_buf, 999, 999), EPERM,
              "uid 70 cannot give away file to uid 999");
    CHECK_RET(check_owner(path_buf, test_uid, test_gid), 0,
              "self-owned file unchanged after denied chown");

    /* ── Cleanup ────────────────────────────────────────── */
    switch_user(0, 0);
    /* tmpfs */
    snprintf(path_buf, sizeof(path_buf), "%s/postgres_file", dir_template);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/root_file", dir_template);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/chown_self", dir_template);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/fchown_test", dir_template);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/postgres_dir", dir_template);
    rmdir(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/root_dir", dir_template);
    rmdir(path_buf);
    rmdir(dir_template);
    free(dir_template);
    /* ext4 */
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_file", root_test_dir);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_file", root_test_dir);
    unlink(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_dir", root_test_dir);
    rmdir(path_buf);
    snprintf(path_buf, sizeof(path_buf), "%s/ext4_noroot_dir", root_test_dir);
    rmdir(path_buf);
    rmdir(root_test_dir);

    TEST_DONE();
    return 0;
}
