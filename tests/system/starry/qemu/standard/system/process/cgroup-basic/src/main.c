#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include "test_framework.h"

#include <errno.h>
#include <limits.h>
#include <dirent.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static char cgroup_mount[256];
static char v1_mount[256];
static char alias_mount[256];
static char owned_group[512];

static const char *child_path(char out[PATH_MAX], const char *parent, const char *suffix)
{
    snprintf(out, PATH_MAX, "%s%s", parent, suffix);
    return out;
}

#define GROUP(suffix) child_path((char[PATH_MAX]){0}, owned_group, suffix)
#define ALIAS(suffix) child_path((char[PATH_MAX]){0}, alias_mount, suffix)
#define ROOT(suffix) child_path((char[PATH_MAX]){0}, cgroup_mount, suffix)
#define CLONE_INTO_CGROUP (1ULL << 33)

struct clone_args {
    unsigned long long flags;
    unsigned long long pidfd;
    unsigned long long child_tid;
    unsigned long long parent_tid;
    unsigned long long exit_signal;
    unsigned long long stack;
    unsigned long long stack_size;
    unsigned long long tls;
    unsigned long long set_tid;
    unsigned long long set_tid_size;
    unsigned long long cgroup;
};

#define FSOPEN_CLOEXEC 0x00000001
#define FSCONFIG_CMD_CREATE 6
#define FSMOUNT_CLOEXEC 0x00000001
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004

static int contains_pids(char *controllers)
{
    char *save;
    for (char *token = strtok_r(controllers, " \t\r\n", &save);
         token != NULL; token = strtok_r(NULL, " \t\r\n", &save)) {
        if (strcmp(token, "pids") == 0)
            return 1;
    }
    return 0;
}

/* fsopen captures the hierarchy root. CREATE in a temporary cgroup
 * namespace must not publish mount options to the global hierarchy. In
 * particular a legacy mount from the initial namespace would clear nsdelegate
 * and could hide a broken suite baseline. */
static int mount_cgroup_view(const char *path)
{
    int nsfd = open("/proc/self/ns/cgroup", O_RDONLY | O_CLOEXEC);
    if (nsfd < 0)
        return -1;
    int fsfd = syscall(SYS_fsopen, "cgroup2", FSOPEN_CLOEXEC);
    int mfd = -1;
    int result = -1;
    int saved_errno;
    if (fsfd < 0 || unshare(CLONE_NEWCGROUP) != 0)
        goto out;
    int configured = syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE,
                             NULL, NULL, 0);
    int configure_errno = errno;
    int restored = setns(nsfd, CLONE_NEWCGROUP);
    CHECK_CLEANUP(restored == 0, "restore cgroup namespace after preparing a cgroup2 view");
    if (restored != 0)
        goto out;
    errno = configure_errno;
    if (configured != 0)
        goto out;
    mfd = syscall(SYS_fsmount, fsfd, FSMOUNT_CLOEXEC, 0);
    if (mfd >= 0)
        result = syscall(SYS_move_mount, mfd, "", AT_FDCWD, path,
                         MOVE_MOUNT_F_EMPTY_PATH);
out:
    saved_errno = errno;
    if (mfd >= 0)
        CHECK_CLEANUP(close(mfd) == 0, "close cgroup2 mount descriptor");
    if (fsfd >= 0)
        CHECK_CLEANUP(close(fsfd) == 0, "close cgroup2 context descriptor");
    CHECK_CLEANUP(close(nsfd) == 0, "close original cgroup namespace descriptor");
    errno = saved_errno;
    return result;
}

static int expect_mkdir_ok(const char *path, const char *msg)
{
    errno = 0;
    int ret = mkdir(path, 0755);
    CHECK(ret == 0, msg);
    return ret;
}

static void expect_mkdir_errno(const char *path, int expected_errno, const char *msg)
{
    errno = 0;
    int ret = mkdir(path, 0755);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == expected_errno, msg);
}

static int remove_owned_group(const char *path)
{
    char message[PATH_MAX + sizeof("remove owned cgroup: ")];
    snprintf(message, sizeof(message), "remove owned cgroup: %s", path);
    int ret = rmdir(path);
    CHECK_CLEANUP(ret == 0, message);
    return ret;
}

static void expect_rmdir_errno(const char *path, int expected_errno, const char *msg)
{
    errno = 0;
    int ret = rmdir(path);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == expected_errno, msg);
}

static int expect_open_create_errno(const char *path, int expected_errno, const char *msg)
{
    errno = 0;
    int fd = open(path, O_CREAT | O_WRONLY, 0644);
    int saved_errno = errno;
    if (fd >= 0) {
        CHECK_CLEANUP(close(fd) == 0, "close cgroup test descriptor");
    }
    errno = saved_errno;
    CHECK(fd == -1 && saved_errno == expected_errno, msg);
    return fd >= 0;
}

static void expect_open_dir_errno(const char *path, int expected_errno, const char *msg)
{
    errno = 0;
    int fd = open(path, O_RDONLY | O_DIRECTORY);
    int saved_errno = errno;
    if (fd >= 0) {
        CHECK_CLEANUP(close(fd) == 0, "close cgroup test descriptor");
    }
    errno = saved_errno;
    CHECK(fd == -1 && saved_errno == expected_errno, msg);
}

static void expect_path_exists(const char *path, const char *msg)
{
    struct stat st;
    errno = 0;
    int ret = stat(path, &st);
    CHECK(ret == 0, msg);
}

static void expect_path_missing(const char *path, const char *msg)
{
    struct stat st;
    errno = 0;
    int ret = stat(path, &st);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == ENOENT, msg);
}

static ssize_t read_text_file(const char *path, char *buf, size_t cap)
{
    if (cap == 0) {
        errno = EINVAL;
        return -1;
    }

    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }

    errno = 0;
    ssize_t nread = read(fd, buf, cap - 1);
    int saved_errno = errno;
    if (nread >= 0) {
        buf[nread] = '\0';
    }

    CHECK_CLEANUP(close(fd) == 0, "close cgroup test descriptor");
    errno = saved_errno;
    return nread;
}

static void expect_empty_file(const char *path, const char *msg)
{
    char buf[16];
    ssize_t nread = read_text_file(path, buf, sizeof(buf));
    CHECK(nread == 0, msg);
}

static int buffer_contains_pid(const char *buf, pid_t pid)
{
    const char *cursor = buf;

    while (*cursor != '\0') {
        char *end = NULL;
        errno = 0;
        long value = strtol(cursor, &end, 10);
        if (cursor != end && errno == 0 && value == (long)pid) {
            return 1;
        }

        while (*cursor != '\0' && *cursor != '\n') {
            cursor++;
        }
        while (*cursor == '\n' || *cursor == '\r') {
            cursor++;
        }
    }

    return 0;
}

static void expect_write_errno(const char *path, const char *data,
                               int expected_errno, const char *msg)
{
    int fd = open(path, O_WRONLY);
    if (fd < 0) {
        CHECK(0, msg);
        return;
    }

    errno = 0;
    ssize_t written = write(fd, data, strlen(data));
    int saved_errno = errno;
    CHECK_CLEANUP(close(fd) == 0, "close cgroup test descriptor");
    errno = saved_errno;
    CHECK(written == -1 && saved_errno == expected_errno, msg);
}

static int expect_link_errno(const char *old_path, const char *new_path,
                              int expected_errno, const char *msg)
{
    errno = 0;
    int ret = link(old_path, new_path);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == expected_errno, msg);
    return ret == 0;
}

static int expect_symlink_errno(const char *target, const char *link_path,
                                 int expected_errno, const char *msg)
{
    errno = 0;
    int ret = symlink(target, link_path);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == expected_errno, msg);
    return ret == 0;
}

static int expect_rename_errno(const char *old_path, const char *new_path,
                                int expected_errno, const char *msg)
{
    errno = 0;
    int ret = rename(old_path, new_path);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == expected_errno, msg);
    return ret == 0;
}

static int expect_chdir_ok(const char *path, const char *msg)
{
    errno = 0;
    int ret = chdir(path);
    CHECK(ret == 0, msg);
    return ret;
}

static void expect_clone_into_cgroup(const char *path, const char *msg)
{
    int cgroup_fd = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (cgroup_fd < 0) {
        CHECK(0, msg);
        return;
    }

    struct clone_args args = {
        .flags = CLONE_INTO_CGROUP,
        .exit_signal = SIGCHLD,
        .cgroup = (unsigned long long)cgroup_fd,
    };
    errno = 0;
    pid_t pid = (pid_t)syscall(SYS_clone3, &args, sizeof(args));
    if (pid == 0) {
        char buf[128];
        ssize_t nread = read_text_file(GROUP("/into/cgroup.procs"),
                                       buf, sizeof(buf));
        int ok = nread >= 0 && buffer_contains_pid(buf, getpid());
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : !ok);
    }

    int saved_errno = errno;
    int status = 0;
    pid_t waited = -1;
    if (pid > 0) {
        do {
            waited = waitpid(pid, &status, 0);
        } while (waited < 0 && errno == EINTR);
        CHECK_CLEANUP(waited == pid, "reap clone3 child");
        errno = 0;
        if (waited == pid && WIFEXITED(status) && WEXITSTATUS(status) == STARRY_TEST_STATUS_CLEANUP_FAILED)
            CHECK_CLEANUP(0, "clone3 child failed to close its cgroup descriptor");
    }
    CHECK_CLEANUP(close(cgroup_fd) == 0, "close clone3 target descriptor");
    errno = saved_errno;
    CHECK(pid > 0 && waited == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          msg);
}

struct cgroup_file_handle {
    unsigned int length;
    int type;
    uint64_t id;
};

static void check_cgroup_handle(const char *path)
{
    struct cgroup_file_handle named = {.length = sizeof(named.id)};
    int mount_id;
    long ret = syscall(SYS_name_to_handle_at, AT_FDCWD, path, &named, &mount_id, 0);
    CHECK(ret == 0 && named.length == sizeof(named.id) && named.type == 0xfe && named.id != 0,
          "cgroup supplies its stable kernfs ID in an eight-byte handle");
    if (ret != 0) {
        return;
    }

    int fd = open(path, O_PATH | O_DIRECTORY);
    CHECK(fd >= 0, "open cgroup for AT_EMPTY_PATH lookup");
    if (fd >= 0) {
        struct cgroup_file_handle empty = {.length = sizeof(empty.id)};
        int fd_mount_id;
        ret = syscall(SYS_name_to_handle_at, fd, "", &empty, &fd_mount_id, AT_EMPTY_PATH);
        CHECK(ret == 0 && empty.length == sizeof(empty.id) && empty.type == named.type &&
              empty.id == named.id && fd_mount_id == mount_id,
              "cgroup descriptor and path export the same handle");
        CHECK_CLEANUP(close(fd) == 0, "close cgroup test descriptor");
    }

    if (expect_mkdir_ok(alias_mount, "create cgroup bind mountpoint") != 0)
        return;
    int bound = mount(path, alias_mount, NULL, MS_BIND, NULL) == 0;
    CHECK(bound, "bind mount the child cgroup");
    if (bound) {
        struct cgroup_file_handle alias = {.length = sizeof(alias.id)};
        int alias_id;
        ret = syscall(SYS_name_to_handle_at, AT_FDCWD, alias_mount, &alias, &alias_id, 0);
        CHECK(ret == 0 && alias.length == named.length && alias.type == named.type &&
              alias.id == named.id, "bind mount exports the same cgroup handle");
        CHECK_CLEANUP(umount(alias_mount) == 0, "unmount cgroup bind view");
    }
    CHECK_CLEANUP(rmdir(alias_mount) == 0, "remove cgroup bind mountpoint");
}

static void check_shared_cgroup_slot(void)
{
    const char *left = GROUP("/view-slot");
    const char *right = ALIAS("/view-slot");
    int slot = 0, new_child = 0, stale_child = 0, old_fd = -1;
    if (expect_mkdir_ok(alias_mount, "create second cgroup mountpoint") != 0)
        return;
    int mounted = 0;
    int nsfd = open("/proc/self/ns/cgroup", O_RDONLY | O_CLOEXEC);
    CHECK(nsfd >= 0, "save namespace for the second cgroup view");
    if (nsfd < 0)
        goto cleanup;
    /* Keep the legacy mount assertion, rooted at the owned subtree. A
     * non-initial namespace cannot publish global cgroup2 mount options. */
    int unshared = unshare(CLONE_NEWCGROUP) == 0;
    CHECK(unshared, "create temporary cgroup namespace rooted at the owned subtree");
    if (unshared) {
        mounted = mount("none", alias_mount, "cgroup2", 0, NULL) == 0;
        CHECK(mounted, "mount another view of the owned subtree with legacy mount");
        CHECK_CLEANUP(setns(nsfd, CLONE_NEWCGROUP) == 0,
                      "restore cgroup namespace after mounting the second view");
    }
    CHECK_CLEANUP(close(nsfd) == 0, "close saved cgroup namespace for second view");
    if (!mounted || __cleanup_failure)
        goto cleanup;

    slot = syscall(SYS_mkdirat, AT_FDCWD, left, 0755) == 0;
    CHECK(slot, "create child from the first view");
    if (!slot)
        goto cleanup;
    old_fd = syscall(SYS_openat, AT_FDCWD, left, O_RDONLY | O_DIRECTORY, 0);
    CHECK(old_fd >= 0, "keep the old first-view directory open");
    if (old_fd < 0)
        goto cleanup;
    int removed = syscall(SYS_unlinkat, AT_FDCWD, right, AT_REMOVEDIR) == 0;
    CHECK(removed, "remove that child from the other view");
    if (!removed)
        goto cleanup;
    slot = 0;
    expect_path_missing(left, "the first view does not return a removed cached child");

    slot = syscall(SYS_mkdirat, AT_FDCWD, right, 0755) == 0;
    CHECK(slot, "recreate the same name from the other view");
    if (!slot)
        goto cleanup;
    new_child = syscall(SYS_mkdirat, AT_FDCWD, ALIAS("/view-slot/new-child"), 0755) == 0;
    CHECK(new_child, "create a child only in the replacement");
    if (!new_child)
        goto cleanup;
    expect_path_exists(GROUP("/view-slot/new-child"),
                       "the first view resolves the replacement and its child");
    errno = 0;
    int ret = syscall(SYS_mkdirat, old_fd, "must-not-publish", 0755);
    stale_child = ret == 0;
    CHECK(ret == -1 && errno == ENOENT,
          "a retired dirfd cannot mutate the old or replacement group");
    expect_path_missing(GROUP("/view-slot/must-not-publish"),
                        "the failed stale-dirfd mutation leaves the replacement unchanged");

cleanup:
    if (stale_child)
        CHECK_CLEANUP(syscall(SYS_unlinkat, old_fd, "must-not-publish", AT_REMOVEDIR) == 0,
                      "remove child unexpectedly created through the stale cgroup dirfd");
    if (new_child)
        remove_owned_group(GROUP("/view-slot/new-child"));
    if (slot)
        remove_owned_group(left);
    if (old_fd >= 0)
        CHECK_CLEANUP(close(old_fd) == 0, "close stale cgroup dirfd");
    if (mounted)
        CHECK_CLEANUP(umount(alias_mount) == 0, "unmount the second cgroup view");
    CHECK_CLEANUP(rmdir(alias_mount) == 0, "remove the second mountpoint");
}

static void check_control_entries(const char *path, const char *child_name, int pids_enabled)
{
    struct {
        const char *name;
        mode_t mode;
        unsigned int count;
        ino_t ino;
    } controls[] = {
        {"cgroup.controllers", 0444, 0, 0},
        {"cgroup.procs", 0644, 0, 0},
        {"cgroup.subtree_control", 0644, 0, 0},
        {"pids.max", 0644, 0, 0},
        {"pids.current", 0444, 0, 0},
        {"pids.peak", 0444, 0, 0},
        {"pids.events", 0444, 0, 0},
    };
    const size_t n = sizeof(controls) / sizeof(controls[0]);
    DIR *dir = opendir(path);
    CHECK(dir != NULL, "open cgroup to compare directory entries and fresh lookups");
    if (!dir)
        return;
    int children = 0;
    struct dirent *entry;
    errno = 0;
    while ((entry = readdir(dir)) != NULL) {
        if (strcmp(entry->d_name, child_name) == 0)
            children++;
        for (size_t i = 0; i < n; i++) {
            if (strcmp(entry->d_name, controls[i].name) == 0) {
                controls[i].count++;
                controls[i].ino = entry->d_ino;
                break;
            }
        }
    }
    CHECK(errno == 0, "read cgroup directory to completion");
    CHECK_CLEANUP(closedir(dir) == 0, "close cgroup directory stream");
    CHECK(children == 1, "dynamic child remains visible alongside control files");

    for (size_t i = 0; i < n; i++) {
        const char *name = controls[i].name;
        char full[PATH_MAX];
        snprintf(full, sizeof(full), "%s/%s", path, name);
        struct stat st;
        errno = 0;
        int ret = stat(full, &st);
        if (!pids_enabled && strncmp(name, "pids.", 5) == 0) {
            CHECK(controls[i].count == 0 && ret == -1 && errno == ENOENT, full);
        } else {
            CHECK(controls[i].count == 1 && ret == 0 && st.st_ino == controls[i].ino &&
                  S_ISREG(st.st_mode) && (st.st_mode & 0777) == controls[i].mode, full);
        }
    }
}

static void check_overlay_handle(const char *lower)
{
    char merged[256];
    int resolved = test_workspace_path(merged, sizeof(merged), "overlay");
    CHECK(resolved == 0, "resolve private overlay mountpoint");
    if (resolved != 0 || expect_mkdir_ok(merged, "allocate overlay mountpoint") != 0)
        return;
    char options[PATH_MAX + sizeof("lowerdir=")];
    snprintf(options, sizeof(options), "lowerdir=%s", lower);
    int mounted = mount("overlay", merged, "overlay", 0, options);
    CHECK(mounted == 0, "mount read-only overlay over cgroup lower directory");
    if (mounted == 0) {
        struct { unsigned int length; int type; uint64_t id[2]; } handle = {.length = 16};
        int mount_id;
        long ret = syscall(SYS_name_to_handle_at, AT_FDCWD, merged, &handle, &mount_id, 0);
        CHECK(ret == 0 && handle.type != 0xfe, "merged overlay must not expose a kernfs handle");
        CHECK_CLEANUP(umount2(merged, 0) == 0, "unmount overlay");
    }
    CHECK_CLEANUP(rmdir(merged) == 0, "remove overlay mountpoint");
}

static int write_control(const char *procs, const char *value)
{
    int fd = open(procs, O_WRONLY);
    if (fd < 0)
        return -1;
    size_t len = strlen(value);
    ssize_t n = write(fd, value, len);
    int saved = n < 0 ? errno : n == (ssize_t)len ? 0 : EIO;
    CHECK_CLEANUP(close(fd) == 0, "close cgroup control descriptor");
    errno = saved;
    return n == (ssize_t)len ? 0 : -1;
}

/* Observe the final path both before and after removing its ancestry.
 * WNOWAIT keeps the procfs entry live without relying on a time delay. */
static void test_zombie_membership(const char *name)
{
    if (expect_mkdir_ok(GROUP("/zombie"), "create zombie parent") != 0)
        return;
    if (expect_mkdir_ok(GROUP("/zombie/subgroup"), "create final cgroup") != 0) {
        remove_owned_group(GROUP("/zombie"));
        return;
    }

    pid_t child = fork();
    if (child == 0)
        _exit(write_control(GROUP("/zombie/subgroup/cgroup.procs"), "0") == 0 ? 0 : 1);

    siginfo_t info = {0};
    int exited = child > 0 && waitid(P_PID, child, &info, WEXITED | WNOWAIT) == 0 &&
                 info.si_pid == child && info.si_code == CLD_EXITED && info.si_status == 0;
    CHECK(exited, "wait for cgroup member to exit without reaping");
    char path[64], expected[512], actual[512];
    snprintf(path, sizeof(path), "/proc/%d/cgroup", child);
    if (exited) {
        snprintf(expected, sizeof(expected), "0::/%s/zombie/subgroup\n", name);
        CHECK(read_text_file(path, actual, sizeof(actual)) > 0 && !strcmp(expected, actual),
              "procfs retains the final cgroup of an unreaped child");
        expect_empty_file(GROUP("/zombie/subgroup/cgroup.procs"), "exited member left the group");
    }
    remove_owned_group(GROUP("/zombie/subgroup"));
    remove_owned_group(GROUP("/zombie"));
    if (exited) {
        snprintf(expected, sizeof(expected), "0::/%s/zombie/subgroup (deleted)\n", name);
        CHECK(read_text_file(path, actual, sizeof(actual)) > 0 && !strcmp(expected, actual),
              "removed cgroup ancestry remains visible until the zombie is reaped");
    }
    if (child > 0) {
        CHECK_CLEANUP(waitpid(child, NULL, 0) == child, "reap cgroup member");
        CHECK(access(path, F_OK) == -1 && errno == ENOENT, "reaping retires the procfs entry");
    }
}

static void test_delegation(void)
{
    const char *group = "delegated";
    const char *procs = "delegated/cgroup.procs";
    const char *child = "delegated/child";
    const char *child_procs = "delegated/child/cgroup.procs";
    const char *sibling_procs = "delegated-sibling/cgroup.procs";
    const char *blocked = "delegated/blocked-target";
    const uid_t uid = 120;
    const gid_t gid = 127;
    struct stat attributes = {0};

    /* The runner owns a mode-0700 workspace. Enter the subtree before
     * changing credentials so this probes cgroup permissions alone. */
    int cwd = open(".", O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (cwd < 0 || chdir(owned_group) != 0) {
        CHECK(0, "enter owned subtree for delegation");
        if (cwd >= 0)
            close(cwd);
        return;
    }
    if (expect_mkdir_ok(group, "create delegated group") != 0)
        goto restore;
    if (expect_mkdir_ok("delegated-sibling", "create sibling") != 0)
        goto remove_group;
    if (expect_mkdir_ok(blocked, "create blocked target") != 0)
        goto remove_sibling;
    CHECK(chown(group, uid, gid) == 0 && chown(procs, uid, gid) == 0 &&
              chown(sibling_procs, uid, gid) == 0,
          "delegate ownership of the cgroup and its processes file");
    CHECK(stat(group, &attributes) == 0 && attributes.st_uid == uid && attributes.st_gid == gid,
          "delegated cgroup ownership persists across a fresh lookup");
    CHECK(stat(procs, &attributes) == 0 && attributes.st_uid == uid && attributes.st_gid == gid,
          "delegated control-file ownership persists across a fresh lookup");

    CHECK(chmod(group, 0751) == 0 && stat(group, &attributes) == 0 &&
              (attributes.st_mode & 0777) == 0751,
          "cgroup directory chmod persists across a fresh lookup");
    int procs_mode_fd = open(procs, O_WRONLY);
    CHECK(procs_mode_fd >= 0 && fchmod(procs_mode_fd, 0600) == 0 &&
              stat(procs, &attributes) == 0 && (attributes.st_mode & 0777) == 0600,
          "control file fchmod persists across a fresh lookup");
    if (procs_mode_fd >= 0)
        close(procs_mode_fd);
    int opened_as_root = open(sibling_procs, O_WRONLY);
    CHECK(opened_as_root >= 0, "open the migration descriptor before changing credentials");

    pid_t pid = fork();
    if (pid == 0) {
        if (write_control(procs, "0") != 0 || setgid(gid) != 0 || setuid(uid) != 0)
            _exit(1);
        if (mkdir(child, 0750) != 0 || stat(child, &attributes) != 0 ||
            attributes.st_uid != uid || attributes.st_gid != gid ||
            (attributes.st_mode & 0777) != 0750)
            _exit(2);
        if (write_control(child_procs, "0") != 0)
            _exit(3);
        if (write_control(sibling_procs, "0") != -1 || errno != EACCES)
            _exit(4);
        const struct {
            const char *path;
            const char *procs;
        } clone_targets[] = {
            {group, procs},
            {"delegated-sibling", NULL},
            {blocked, NULL},
        };
        for (size_t i = 0; i < sizeof(clone_targets) / sizeof(clone_targets[0]); i++) {
            int target = open(clone_targets[i].path, O_RDONLY | O_DIRECTORY);
            if (target < 0)
                _exit(5 + (int)i * 10);
            struct clone_args args = {
                .flags = CLONE_INTO_CGROUP,
                .exit_signal = SIGCHLD,
                .cgroup = (unsigned long long)target,
            };
            pid_t child_pid = (pid_t)syscall(SYS_clone3, &args, sizeof(args));
            if (child_pid == 0) {
                if (clone_targets[i].procs == NULL)
                    _exit(99);
                char buf[128];
                ssize_t nread = read_text_file(clone_targets[i].procs, buf, sizeof(buf));
                _exit(nread >= 0 && buffer_contains_pid(buf, getpid()) ? 0 : 98);
            }
            int clone_errno = errno;
            close(target);
            int clone_status = 0;
            if (clone_targets[i].procs != NULL) {
                int waited = child_pid > 0 ? waitpid(child_pid, &clone_status, 0) : -1;
                if (child_pid <= 0 || waited != child_pid || !WIFEXITED(clone_status) ||
                    WEXITSTATUS(clone_status) != 0)
                    _exit(12);
            } else {
                if (child_pid != -1 || clone_errno != EACCES)
                    _exit(6 + ((int)i - 1) * 10);
                if (waitpid(-1, &clone_status, WNOHANG) != -1 || errno != ECHILD)
                    _exit(7 + ((int)i - 1) * 10);
            }
        }
        if (opened_as_root < 0 || write(opened_as_root, "0", 1) != 1)
            _exit(8);
        close(opened_as_root);
        _exit(0);
    }
    int status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
              WEXITSTATUS(status) == 0,
          "delegation checks fresh opens and clone3 while inherited migration uses opener credentials");
    if (WIFEXITED(status) && WEXITSTATUS(status) != 0)
        printf("  OBSERVE | delegation child exit=%d\n", WEXITSTATUS(status));
    if (opened_as_root >= 0)
        close(opened_as_root);

    CHECK_CLEANUP(rmdir(child) == 0 || errno == ENOENT, "remove delegated child");
    remove_owned_group(blocked);
remove_sibling:
    remove_owned_group("delegated-sibling");
remove_group:
    remove_owned_group(group);
restore:
    CHECK_CLEANUP(fchdir(cwd) == 0, "restore cwd after delegation");
    CHECK_CLEANUP(close(cwd) == 0, "close original cwd");
}

int main(void)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    TEST_START("cgroup-basic");
    int moved = 0, a = 0, b = 0, into = 0, cwd_group = 0, cwd_child = 0;
    int original_cwd = -1, changed_cwd = 0, regular_file = 0, hard_link = 0, sym = 0;
    const char *rename_group = NULL;

    expect_mkdir_errno("/sys", EEXIST,
                       "mkdir existing sysfs mount root fails with EEXIST");
    expect_mkdir_errno("/sys/fs", EEXIST,
                       "mkdir existing static sysfs directory fails with EEXIST");
    expect_mkdir_errno("/sys/fs/cgroup", EEXIST,
                       "mkdir existing sysfs cgroup mountpoint fails with EEXIST");

    int paths_ok = test_workspace_path(cgroup_mount, sizeof(cgroup_mount), "cgroup2") == 0 &&
                   test_workspace_path(v1_mount, sizeof(v1_mount), "cgroup1") == 0 &&
                   test_workspace_path(alias_mount, sizeof(alias_mount), "alias") == 0;
    CHECK(paths_ok, "resolve private cgroup mountpoints");
    if (!paths_ok) {
        TEST_DONE();
    }
    const char *name = strrchr(getenv("STARRY_TEST_TMPDIR"), '/') + 1;
    snprintf(owned_group, sizeof(owned_group), "%s/%s", cgroup_mount, name);
    char original[PATH_MAX], original_procs[PATH_MAX + sizeof("/cgroup.procs") + sizeof(cgroup_mount)];
    ssize_t len = read_text_file("/proc/self/cgroup", original, sizeof(original));
    int saved = len > 4 && len < (ssize_t)sizeof(original) - 1 &&
                strncmp(original, "0::/", 4) == 0 &&
                strchr(original, '\n') == original + len - 1;
    CHECK(saved, "save original cgroup membership");
    if (!saved || expect_mkdir_ok(cgroup_mount, "mkdir cgroup2 mountpoint") != 0) {
        TEST_DONE();
    }
    snprintf(original_procs, sizeof(original_procs), "%s%.*s/cgroup.procs",
             cgroup_mount, len == 5 ? 0 : (int)len - 4, original + 3);


    errno = 0;
    int ret = mount_cgroup_view(cgroup_mount);
    int mount_errno = errno;
    errno = mount_errno;
    CHECK(ret == 0, "mount cgroup2 succeeds");
    if (ret != 0) {
        printf("  OBSERVE | mount cgroup2 failed errno=%d (%s)\n",
               mount_errno, strerror(mount_errno));
        goto remove_mountpoint;
    }

    expect_mkdir_errno(cgroup_mount, EEXIST,
                       "mkdir cgroup2 mount root fails with EEXIST");

    char buf[PATH_MAX];
    ssize_t nread = read_text_file(ROOT("/cgroup.controllers"), buf, sizeof(buf));
    CHECK(nread >= 0 && contains_pids(buf),
          "root cgroup.controllers advertises the pids controller");
    nread = read_text_file(ROOT("/cgroup.subtree_control"), buf, sizeof(buf));
    int fixture_ready = nread >= 0 && contains_pids(buf);
    CHECK(fixture_ready, "suite fixture enabled pids in root cgroup.subtree_control");
    if (!fixture_ready || __cleanup_failure)
        goto unmount_cgroup;

    /* A runner hard timeout cannot execute this case's cleanup. */
    if (expect_mkdir_ok(owned_group, "create uniquely named cgroup subtree") != 0)
        goto unmount_cgroup;
    moved = write_control(GROUP("/cgroup.procs"), "0") == 0;
    CHECK(moved, "migrate into the owned cgroup subtree");
    if (!moved)
        goto remove_groups;

    nread = read_text_file(GROUP("/cgroup.procs"), buf, sizeof(buf));
    CHECK(nread >= 0, "read owned subtree cgroup.procs");
    if (nread >= 0) {
        CHECK(buffer_contains_pid(buf, getpid()),
              "owned subtree cgroup.procs contains current process");
    }

    nread = read_text_file(GROUP("/cgroup.controllers"), buf, sizeof(buf));
    int available = nread >= 0 && contains_pids(buf);
    CHECK(available, "owned subtree has an available pids controller");
    if (!available)
        goto restore_membership;
    nread = read_text_file(GROUP("/cgroup.subtree_control"), buf, sizeof(buf));
    CHECK(nread >= 0, "read owned subtree cgroup.subtree_control");
    CHECK(nread == 0, "owned subtree cgroup.subtree_control is initially empty");
    if (nread != 0)
        goto restore_membership;

    expect_write_errno(GROUP("/cgroup.subtree_control"), "+not-a-controller",
                       EINVAL, "unknown controller is rejected with EINVAL");
    expect_empty_file(GROUP("/cgroup.subtree_control"),
                      "unknown controller rejection leaves subtree_control unchanged");

    a = expect_mkdir_ok(GROUP("/a"), "mkdir child cgroup a succeeds") == 0;
    if (!a)
        goto restore_membership;
    expect_path_exists(GROUP("/a"), "child cgroup a exists");
    errno = 0;
    CHECK(syscall(SYS_unlinkat, AT_FDCWD, GROUP("/a"), 0) == -1 && errno == EISDIR,
          "unlink cannot remove a cgroup directory");
    expect_mkdir_errno(GROUP("/a/cgroup.procs"), EEXIST,
                       "mkdir cannot replace a cgroup control file");
    errno = 0;
    CHECK(syscall(SYS_unlinkat, AT_FDCWD, GROUP("/a/cgroup.procs"), 0) == -1 && errno == EPERM,
          "unlink cannot remove a cgroup control file");
    expect_rmdir_errno(GROUP("/a/cgroup.procs"), ENOTDIR,
                       "rmdir cannot remove a cgroup control file");
    check_cgroup_handle(GROUP("/a"));
    if (__cleanup_failure)
        goto restore_membership;
    check_shared_cgroup_slot();
    if (__cleanup_failure)
        goto restore_membership;
    check_overlay_handle(GROUP("/a"));
    b = expect_mkdir_ok(GROUP("/a/b"), "mkdir nested child cgroup succeeds") == 0;
    if (!b)
        goto restore_membership;
    check_control_entries(GROUP("/a"), "b", 0);
    expect_empty_file(GROUP("/a/cgroup.procs"),
                      "child cgroup.procs is empty before migration exists");
    expect_empty_file(GROUP("/a/cgroup.controllers"),
                      "child cgroup.controllers is empty before pids is enabled");
    expect_empty_file(GROUP("/a/cgroup.subtree_control"),
                      "child cgroup.subtree_control is initially empty");
    expect_mkdir_errno(GROUP("/a"), EEXIST,
                       "duplicate mkdir child cgroup fails with EEXIST");

    ret = write_control(GROUP("/cgroup.subtree_control"), "+pids");
    CHECK(ret == 0, "enable pids only for children of the owned subtree");
    if (ret != 0)
        goto restore_membership;
    check_control_entries(GROUP("/a"), "b", 1);

    expect_rmdir_errno(GROUP("/a"), EBUSY,
                       "rmdir cgroup with child fails with EBUSY");
    expect_path_exists(GROUP("/a"), "parent cgroup remains after failed rmdir");
    expect_path_exists(GROUP("/a/b"), "child cgroup remains after failed parent rmdir");
    if (remove_owned_group(GROUP("/a/b")) != 0)
        goto restore_membership;
    b = 0;
    errno = 0;
    CHECK_CLEANUP(access(GROUP("/a/b"), F_OK) == -1 && errno == ENOENT,
                  "read back that the removed nested cgroup is missing");
    if (remove_owned_group(GROUP("/a")) != 0)
        goto restore_membership;
    a = 0;
    errno = 0;
    CHECK_CLEANUP(access(GROUP("/a"), F_OK) == -1 && errno == ENOENT,
                  "read back that the removed child cgroup is missing");

    test_zombie_membership(name);
    test_delegation();
    into = expect_mkdir_ok(GROUP("/into"), "mkdir clone3 target cgroup succeeds") == 0;
    if (!into)
        goto restore_membership;
    expect_clone_into_cgroup(GROUP("/into"),
                             "clone3 CLONE_INTO_CGROUP starts child in target cgroup");
    if (__cleanup_failure)
        goto restore_membership;

    original_cwd = open(".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(original_cwd >= 0, "save cwd for the cgroup cache regression");
    if (original_cwd < 0)
        goto restore_membership;
    cwd_group = expect_mkdir_ok(GROUP("/cwd-cache"), "mkdir cgroup for cwd cache regression") == 0;
    if (!cwd_group)
        goto restore_membership;
    changed_cwd = expect_chdir_ok(GROUP("/cwd-cache"), "chdir into cgroup for cwd cache regression") == 0;
    if (!changed_cwd)
        goto restore_membership;
    cwd_child = expect_mkdir_ok("b", "relative mkdir child cgroup from cwd succeeds") == 0;
    if (!cwd_child)
        goto restore_membership;
    if (remove_owned_group(GROUP("/cwd-cache/b")) != 0)
        goto restore_membership;
    cwd_child = 0;
    expect_open_dir_errno("b", ENOENT,
                          "relative open after absolute rmdir does not return stale cgroup");
    int cwd_restored = fchdir(original_cwd);
    CHECK_CLEANUP(cwd_restored == 0, "restore saved cwd after the cgroup cache regression");
    if (cwd_restored != 0)
        goto restore_membership;
    changed_cwd = 0;
    CHECK_CLEANUP(close(original_cwd) == 0, "close saved cwd descriptor");
    original_cwd = -1;

    regular_file = expect_open_create_errno(GROUP("/user.file"), EPERM,
                             "open O_CREAT regular file in cgroupfs fails with EPERM");
    expect_path_missing(GROUP("/user.file"),
                        "failed open O_CREAT leaves no regular file");
    hard_link = expect_link_errno(GROUP("/cgroup.procs"), GROUP("/procs.link"),
                                  EPERM, "hard link in cgroupfs fails with EPERM");
    expect_path_missing(GROUP("/procs.link"),
                        "failed hard link leaves no new path");
    sym = expect_symlink_errno("x", GROUP("/sym"), EPERM,
                               "symlink in cgroupfs fails with EPERM");
    expect_path_missing(GROUP("/sym"), "failed symlink leaves no new path");

    /* Resolve both names only after the case owns their cgroup parent. */
    const char *ren = GROUP("/ren");
    const char *renamed = GROUP("/renamed");
    if (expect_mkdir_ok(ren, "mkdir cgroup for rename negative test succeeds") != 0)
        goto restore_membership;
    rename_group = ren;
    if (expect_rename_errno(ren, renamed, EPERM, "rename cgroup directory fails with EPERM"))
        rename_group = renamed;
    expect_path_exists(ren, "rename failure keeps original cgroup");
    expect_path_missing(renamed, "rename failure leaves destination missing");

    if (expect_mkdir_ok(v1_mount, "mkdir cgroup v1 mountpoint") != 0)
        goto restore_membership;

    errno = 0;
    ret = mount("none", v1_mount, "cgroup", 0, NULL);
    int v1_errno = errno;
    errno = v1_errno;
    CHECK(ret == -1 && v1_errno == ENODEV, "mount cgroup v1 fails with ENODEV");

    if (ret == 0)
        CHECK_CLEANUP(umount(v1_mount) == 0, "unmount unexpectedly supported cgroup v1");
    CHECK_CLEANUP(rmdir(v1_mount) == 0, "remove private cgroup v1 mountpoint");

restore_membership:
    if (changed_cwd)
        CHECK_CLEANUP(fchdir(original_cwd) == 0, "restore saved cwd after early failure");
    if (original_cwd >= 0)
        CHECK_CLEANUP(close(original_cwd) == 0, "close saved cwd descriptor on cleanup");
    if (moved) {
        CHECK_CLEANUP(write_control(original_procs, "0") == 0, "restore original cgroup membership");
        errno = 0;
        CHECK_CLEANUP(read_text_file("/proc/self/cgroup", buf, sizeof(buf)) == len &&
                      strcmp(buf, original) == 0, "read back original cgroup membership");
    }
remove_groups:
    if (rename_group)
        remove_owned_group(rename_group);
    if (sym)
        CHECK_CLEANUP(unlink(GROUP("/sym")) == 0, "remove unexpectedly created symlink");
    if (hard_link)
        CHECK_CLEANUP(unlink(GROUP("/procs.link")) == 0, "remove unexpectedly created hard link");
    if (regular_file)
        CHECK_CLEANUP(unlink(GROUP("/user.file")) == 0, "remove unexpectedly created regular file");
    if (cwd_child)
        remove_owned_group(GROUP("/cwd-cache/b"));
    if (cwd_group)
        remove_owned_group(GROUP("/cwd-cache"));
    if (into)
        remove_owned_group(GROUP("/into"));
    if (b)
        remove_owned_group(GROUP("/a/b"));
    if (a)
        remove_owned_group(GROUP("/a"));
    remove_owned_group(owned_group);
unmount_cgroup:
    CHECK_CLEANUP(umount(cgroup_mount) == 0, "unmount private cgroup2");
remove_mountpoint:
    CHECK_CLEANUP(rmdir(cgroup_mount) == 0, "remove private cgroup2 mountpoint");
    TEST_DONE();
}
