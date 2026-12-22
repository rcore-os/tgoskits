#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include "../../../../../../common/include/test_framework.h"

#include <errno.h>
#include <limits.h>
#include <dirent.h>
#include <fcntl.h>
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
static char alias_group[512];

static const char *child_path(char out[PATH_MAX], const char *parent, const char *suffix)
{
    snprintf(out, PATH_MAX, "%s%s", parent, suffix);
    return out;
}

#define GROUP(suffix) child_path((char[PATH_MAX]){0}, owned_group, suffix)
#define ALIAS(suffix) child_path((char[PATH_MAX]){0}, alias_group, suffix)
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

static void expect_rmdir_ok(const char *path, const char *msg)
{
    errno = 0;
    int ret = rmdir(path);
    CHECK(ret == 0, msg);
}

static void expect_rmdir_errno(const char *path, int expected_errno, const char *msg)
{
    errno = 0;
    int ret = rmdir(path);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == expected_errno, msg);
}

static void expect_open_create_errno(const char *path, int expected_errno, const char *msg)
{
    errno = 0;
    int fd = open(path, O_CREAT | O_WRONLY, 0644);
    int saved_errno = errno;
    if (fd >= 0) {
        CHECK(close(fd) == 0, "close cgroup test descriptor");
    }
    errno = saved_errno;
    CHECK(fd == -1 && saved_errno == expected_errno, msg);
}

static void expect_open_dir_errno(const char *path, int expected_errno, const char *msg)
{
    errno = 0;
    int fd = open(path, O_RDONLY | O_DIRECTORY);
    int saved_errno = errno;
    if (fd >= 0) {
        CHECK(close(fd) == 0, "close cgroup test descriptor");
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

    CHECK(close(fd) == 0, "close cgroup test descriptor");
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
    CHECK(close(fd) == 0, "close cgroup test descriptor");
    errno = saved_errno;
    CHECK(written == -1 && saved_errno == expected_errno, msg);
}

static void expect_link_errno(const char *old_path, const char *new_path,
                              int expected_errno, const char *msg)
{
    errno = 0;
    int ret = link(old_path, new_path);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == expected_errno, msg);
}

static void expect_symlink_errno(const char *target, const char *link_path,
                                 int expected_errno, const char *msg)
{
    errno = 0;
    int ret = symlink(target, link_path);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == expected_errno, msg);
}

static void expect_rename_errno(const char *old_path, const char *new_path,
                                int expected_errno, const char *msg)
{
    errno = 0;
    int ret = rename(old_path, new_path);
    int saved_errno = errno;
    CHECK(ret == -1 && saved_errno == expected_errno, msg);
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
        _exit(nread >= 0 && buffer_contains_pid(buf, getpid()) ? 0 : 1);
    }

    int saved_errno = errno;
    int status = 0;
    pid_t waited = -1;
    if (pid > 0) {
        do {
            waited = waitpid(pid, &status, 0);
        } while (waited < 0 && errno == EINTR);
    }
    CHECK(close(cgroup_fd) == 0, "close clone3 target descriptor");
    errno = saved_errno;
    CHECK(pid > 0 && waited == pid, "reap clone3 child");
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
        CHECK(close(fd) == 0, "close cgroup test descriptor");
    }
}


static void check_shared_cgroup_slot(void)
{
    const char *left = GROUP("/view-slot");
    const char *right = ALIAS("/view-slot");
    if (expect_mkdir_ok(alias_mount, "create second cgroup mountpoint") != 0)
        return;
    int ret = mount("none", alias_mount, "cgroup2", 0, NULL);
    CHECK(ret == 0, "mount another view of the same cgroup hierarchy");
    if (ret != 0)
        goto remove_mountpoint;

    CHECK(syscall(SYS_mkdirat, AT_FDCWD, left, 0755) == 0,
          "create child from the first view");
    int old_fd = syscall(SYS_openat, AT_FDCWD, left, O_RDONLY | O_DIRECTORY, 0);
    CHECK(old_fd >= 0, "keep the old first-view directory open");
    CHECK(syscall(SYS_unlinkat, AT_FDCWD, right, AT_REMOVEDIR) == 0,
          "remove that child from the other view");
    expect_path_missing(left, "the first view does not return a removed cached child");

    CHECK(syscall(SYS_mkdirat, AT_FDCWD, right, 0755) == 0,
          "recreate the same name from the other view");
    CHECK(syscall(SYS_mkdirat, AT_FDCWD, ALIAS("/view-slot/new-child"), 0755) == 0,
          "create a child only in the replacement");
    expect_path_exists(GROUP("/view-slot/new-child"),
                       "the first view resolves the replacement and its child");
    if (old_fd >= 0) {
        errno = 0;
        ret = syscall(SYS_mkdirat, old_fd, "must-not-publish", 0755);
        CHECK(ret == -1 && errno == ENOENT,
              "a retired dirfd cannot mutate the old or replacement group");
        CHECK(close(old_fd) == 0, "close cgroup test descriptor");
    }
    expect_path_missing(GROUP("/view-slot/must-not-publish"),
                        "the failed stale-dirfd mutation leaves the replacement unchanged");

    expect_rmdir_ok(ALIAS("/view-slot/new-child"), "remove the replacement's child");
    expect_rmdir_ok(right, "remove the replacement");
    CHECK(umount(alias_mount) == 0, "unmount the second cgroup view");
remove_mountpoint:
    CHECK(rmdir(alias_mount) == 0, "remove the second mountpoint");
}

static void check_control_inode(const char *path)
{
    DIR *dir = opendir(path);
    CHECK(dir != NULL, "open cgroup to compare directory and file inode identities");
    if (!dir) return;
    int seen = 0;
    struct dirent *entry;
    while ((entry = readdir(dir)) != NULL) {
        if (strcmp(entry->d_name, "cgroup.procs")) continue;
        struct stat st;
        char full[PATH_MAX];
        snprintf(full, sizeof(full), "%s/cgroup.procs", path);
        CHECK(stat(full, &st) == 0 && st.st_ino == entry->d_ino,
              "cgroup.procs readdir inode matches stat through a fresh parent lookup");
        seen = 1;
    }
    CHECK(seen, "cgroup.procs was enumerated");
    CHECK(closedir(dir) == 0, "close cgroup directory stream");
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
        CHECK(umount2(merged, 0) == 0, "unmount overlay");
    }
    CHECK(rmdir(merged) == 0, "remove overlay mountpoint");
}

static int write_control(const char *procs, const char *value)
{
    int fd = open(procs, O_WRONLY);
    if (fd < 0)
        return -1;
    size_t len = strlen(value);
    ssize_t n = write(fd, value, len);
    int saved = errno;
    CHECK(close(fd) == 0, "close cgroup control descriptor");
    errno = saved;
    return n == (ssize_t)len ? 0 : -1;
}

static void remove_owned_path(const char *path)
{
    if (rmdir(path) != 0)
        CHECK(errno == ENOENT, "remove remaining owned cgroup");
}

static void remove_unexpected_file(const char *path)
{
    struct stat st;
    if (lstat(path, &st) == 0)
        CHECK(unlink(path) == 0, "remove file created by a failed negative assertion");
    else
        CHECK(errno == ENOENT, "check that the negative assertion left no file");
}

int main(void)
{
    TEST_START("cgroup-basic");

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
    snprintf(alias_group, sizeof(alias_group), "%s/%s", alias_mount, name);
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
    int ret = mount("none", cgroup_mount, "cgroup2", 0, NULL);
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

    /* A runner hard timeout cannot execute this case's cleanup. */
    if (expect_mkdir_ok(owned_group, "create uniquely named cgroup subtree") != 0)
        goto unmount_cgroup;
    int moved = write_control(GROUP("/cgroup.procs"), "0") == 0;
    CHECK(moved, "migrate into the owned cgroup subtree");
    if (!moved)
        goto remove_groups;

    char buf[4096];
    ssize_t nread = read_text_file(GROUP("/cgroup.procs"), buf, sizeof(buf));
    CHECK(nread >= 0, "read owned subtree cgroup.procs");
    if (nread >= 0) {
        CHECK(buffer_contains_pid(buf, getpid()),
              "owned subtree cgroup.procs contains current process");
    }

    nread = read_text_file(ROOT("/cgroup.controllers"), buf, sizeof(buf));
    CHECK(nread >= 0, "read root cgroup.controllers");
    if (nread >= 0) {
        CHECK(strstr(buf, "pids") != NULL,
              "root cgroup.controllers advertises the pids controller");
    }

    /* The hierarchy's +pids switch is monotonic: the kernel has no -pids.
     * Make pids available here without enabling it for our own children,
     * so rejection of an unknown name cannot be mistaken for unavailability. */
    nread = read_text_file(ROOT("/cgroup.subtree_control"), buf, sizeof(buf));
    CHECK(nread >= 0, "read hierarchy root controller state");
    if (nread < 0)
        goto restore_membership;
    if (strstr(buf, "pids") == NULL) {
        ret = write_control(ROOT("/cgroup.subtree_control"), "+pids");
        CHECK(ret == 0, "make pids available to the owned subtree");
        if (ret != 0)
            goto restore_membership;
    }
    nread = read_text_file(GROUP("/cgroup.controllers"), buf, sizeof(buf));
    int available = nread >= 0 && strstr(buf, "pids") != NULL;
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

    expect_mkdir_ok(GROUP("/a"), "mkdir child cgroup a succeeds");
    expect_path_exists(GROUP("/a"), "child cgroup a exists");
    errno = 0;
    CHECK(syscall(SYS_unlinkat, AT_FDCWD, GROUP("/a"), 0) == -1 && errno == EISDIR,
          "unlink cannot remove a cgroup directory");
    expect_rmdir_errno(GROUP("/a/cgroup.procs"), ENOTDIR,
                       "rmdir cannot remove a cgroup control file");
    check_cgroup_handle(GROUP("/a"));
    check_shared_cgroup_slot();
    check_control_inode(GROUP("/a"));
    check_overlay_handle(GROUP("/a"));
    expect_empty_file(GROUP("/a/cgroup.procs"),
                      "child cgroup.procs is empty before migration exists");
    expect_empty_file(GROUP("/a/cgroup.controllers"),
                      "child cgroup.controllers is empty before pids is enabled");
    expect_empty_file(GROUP("/a/cgroup.subtree_control"),
                      "child cgroup.subtree_control is initially empty");
    expect_path_missing(GROUP("/a/pids.max"),
                        "child pids.max is hidden before parent enables pids");
    expect_path_missing(GROUP("/a/pids.current"),
                        "child pids.current is hidden before parent enables pids");
    expect_path_missing(GROUP("/a/pids.peak"),
                        "child pids.peak is hidden before parent enables pids");
    expect_path_missing(GROUP("/a/pids.events"),
                        "child pids.events is hidden before parent enables pids");
    expect_mkdir_errno(GROUP("/a"), EEXIST,
                       "duplicate mkdir child cgroup fails with EEXIST");

    expect_mkdir_ok(GROUP("/a/b"), "mkdir nested child cgroup succeeds");
    expect_rmdir_errno(GROUP("/a"), ENOTEMPTY,
                       "rmdir cgroup with child fails with ENOTEMPTY");
    expect_path_exists(GROUP("/a"), "parent cgroup remains after failed rmdir");
    expect_path_exists(GROUP("/a/b"), "child cgroup remains after failed parent rmdir");
    expect_rmdir_ok(GROUP("/a/b"), "rmdir empty nested cgroup succeeds");
    expect_path_missing(GROUP("/a/b"), "removed nested cgroup is missing");
    expect_rmdir_ok(GROUP("/a"), "rmdir empty child cgroup succeeds");
    expect_path_missing(GROUP("/a"), "removed child cgroup is missing");

    expect_mkdir_ok(GROUP("/into"),
                    "mkdir clone3 target cgroup succeeds");
    expect_clone_into_cgroup(GROUP("/into"),
                             "clone3 CLONE_INTO_CGROUP starts child in target cgroup");
    expect_rmdir_ok(GROUP("/into"),
                    "cleanup clone3 target cgroup succeeds after child exit");

    int original_cwd = open(".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(original_cwd >= 0, "save cwd for the cgroup cache regression");
    if (original_cwd < 0)
        goto restore_membership;
    if (expect_mkdir_ok(GROUP("/cwd-cache"), "mkdir cgroup for cwd cache regression") != 0 ||
        expect_chdir_ok(GROUP("/cwd-cache"), "chdir into cgroup for cwd cache regression") != 0) {
        CHECK(close(original_cwd) == 0, "close saved cwd descriptor");
        goto restore_membership;
    }
    expect_mkdir_ok("b", "relative mkdir child cgroup from cwd succeeds");
    expect_rmdir_ok(GROUP("/cwd-cache/b"),
                    "absolute rmdir removes child created from cwd");
    expect_open_dir_errno("b", ENOENT,
                          "relative open after absolute rmdir does not return stale cgroup");
    int cwd_restored = fchdir(original_cwd);
    CHECK(cwd_restored == 0, "restore saved cwd after the cgroup cache regression");
    CHECK(close(original_cwd) == 0, "close saved cwd descriptor");
    if (cwd_restored != 0)
        goto restore_membership;
    expect_rmdir_ok(GROUP("/cwd-cache"), "cleanup cwd cache regression cgroup");

    expect_open_create_errno(GROUP("/user.file"), EPERM,
                             "open O_CREAT regular file in cgroupfs fails with EPERM");
    expect_path_missing(GROUP("/user.file"),
                        "failed open O_CREAT leaves no regular file");
    expect_link_errno(GROUP("/cgroup.procs"), GROUP("/procs.link"),
                      EPERM, "hard link in cgroupfs fails with EPERM");
    expect_path_missing(GROUP("/procs.link"),
                        "failed hard link leaves no new path");
    expect_symlink_errno("x", GROUP("/sym"), EPERM,
                         "symlink in cgroupfs fails with EPERM");
    expect_path_missing(GROUP("/sym"), "failed symlink leaves no new path");

    expect_mkdir_ok(GROUP("/ren"), "mkdir cgroup for rename negative test succeeds");
    expect_rename_errno(GROUP("/ren"), GROUP("/renamed"), EPERM,
                        "rename cgroup directory fails with EPERM");
    expect_path_exists(GROUP("/ren"), "rename failure keeps original cgroup");
    expect_path_missing(GROUP("/renamed"), "rename failure leaves destination missing");
    expect_rmdir_ok(GROUP("/ren"), "cleanup rename negative test cgroup");

    if (expect_mkdir_ok(v1_mount, "mkdir cgroup v1 mountpoint") != 0)
        goto restore_membership;

    errno = 0;
    ret = mount("none", v1_mount, "cgroup", 0, NULL);
    int v1_errno = errno;
    errno = v1_errno;
    CHECK(ret == -1 && v1_errno == ENODEV, "mount cgroup v1 fails with ENODEV");

    if (ret == 0)
        CHECK(umount(v1_mount) == 0, "unmount unexpectedly supported cgroup v1");
    CHECK(rmdir(v1_mount) == 0, "remove private cgroup v1 mountpoint");

restore_membership:
    CHECK(write_control(original_procs, "0") == 0, "restore original cgroup membership");
    CHECK(read_text_file("/proc/self/cgroup", buf, sizeof(buf)) == len &&
          strcmp(buf, original) == 0, "read back original cgroup membership");
remove_groups:
    /* Only this case can create names under the exclusively acquired subtree. */
    remove_owned_path(GROUP("/view-slot/new-child"));
    remove_owned_path(GROUP("/view-slot/must-not-publish"));
    remove_owned_path(GROUP("/view-slot"));
    remove_owned_path(GROUP("/cwd-cache/b"));
    remove_owned_path(GROUP("/cwd-cache"));
    remove_owned_path(GROUP("/a/b"));
    remove_owned_path(GROUP("/a"));
    remove_owned_path(GROUP("/into"));
    remove_owned_path(GROUP("/renamed"));
    remove_owned_path(GROUP("/ren"));
    remove_unexpected_file(GROUP("/sym"));
    remove_unexpected_file(GROUP("/procs.link"));
    remove_unexpected_file(GROUP("/user.file"));
    CHECK(rmdir(owned_group) == 0, "remove owned cgroup subtree");
unmount_cgroup:
    CHECK(umount(cgroup_mount) == 0, "unmount private cgroup2");
remove_mountpoint:
    CHECK(rmdir(cgroup_mount) == 0, "remove private cgroup2 mountpoint");
    TEST_DONE();
}
