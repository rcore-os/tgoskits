#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include <errno.h>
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

static int __pass = 0;
static int __fail = 0;

#define CHECK(cond, msg) do {                                           \
    if (cond) {                                                         \
        printf("  PASS | %s:%d | %s\n", __FILE__, __LINE__, msg);       \
        __pass++;                                                       \
    } else {                                                            \
        printf("  FAIL | %s:%d | %s | errno=%d (%s)\n",                 \
               __FILE__, __LINE__, msg, errno, strerror(errno));        \
        __fail++;                                                       \
    }                                                                   \
} while (0)

#define TEST_START(name)                                                \
    printf("================================================\n");       \
    printf("  TEST: %s\n", name);                                       \
    printf("  FILE: %s\n", __FILE__);                                   \
    printf("================================================\n")

#define TEST_DONE()                                                     \
    printf("------------------------------------------------\n");       \
    printf("  DONE: %d pass, %d fail\n", __pass, __fail);               \
    printf("================================================\n\n");     \
    return __fail > 0 ? 1 : 0

#define CGROUP2_PATH "/tmp/cg"
#define CGROUP_V1_PATH "/tmp/cg-v1"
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

static void check_mkdir(const char *path, const char *msg)
{
    errno = 0;
    int ret = mkdir(path, 0755);
    int saved_errno = errno;
    CHECK(ret == 0 || saved_errno == EEXIST, msg);
}

static void expect_mkdir_ok(const char *path, const char *msg)
{
    errno = 0;
    int ret = mkdir(path, 0755);
    CHECK(ret == 0, msg);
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
        close(fd);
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
        close(fd);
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

    close(fd);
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
    close(fd);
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

static void expect_chdir_ok(const char *path, const char *msg)
{
    errno = 0;
    int ret = chdir(path);
    CHECK(ret == 0, msg);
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
        ssize_t nread = read_text_file(CGROUP2_PATH "/into/cgroup.procs",
                                       buf, sizeof(buf));
        _exit(nread >= 0 && buffer_contains_pid(buf, getpid()) ? 0 : 1);
    }

    int saved_errno = errno;
    int status = 0;
    int waited = pid > 0 ? waitpid(pid, &status, 0) : -1;
    close(cgroup_fd);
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
        close(fd);
    }
}


static void check_shared_cgroup_slot(void)
{
    const char *other = "/tmp/cg-alias";
    const char *left = CGROUP2_PATH "/view-slot";
    const char *right = "/tmp/cg-alias/view-slot";
    check_mkdir(other, "create second cgroup mountpoint");
    int ret = mount("none", other, "cgroup2", 0, NULL);
    CHECK(ret == 0, "mount another view of the same cgroup hierarchy");
    if (ret != 0) {
        return;
    }

    CHECK(syscall(SYS_mkdirat, AT_FDCWD, left, 0755) == 0,
          "create child from the first view");
    int old_fd = syscall(SYS_openat, AT_FDCWD, left, O_RDONLY | O_DIRECTORY, 0);
    CHECK(old_fd >= 0, "keep the old first-view directory open");
    CHECK(syscall(SYS_unlinkat, AT_FDCWD, right, AT_REMOVEDIR) == 0,
          "remove that child from the other view");
    expect_path_missing(left, "the first view does not return a removed cached child");

    CHECK(syscall(SYS_mkdirat, AT_FDCWD, right, 0755) == 0,
          "recreate the same name from the other view");
    CHECK(syscall(SYS_mkdirat, AT_FDCWD, "/tmp/cg-alias/view-slot/new-child", 0755) == 0,
          "create a child only in the replacement");
    expect_path_exists(CGROUP2_PATH "/view-slot/new-child",
                       "the first view resolves the replacement and its child");
    if (old_fd >= 0) {
        errno = 0;
        ret = syscall(SYS_mkdirat, old_fd, "must-not-publish", 0755);
        CHECK(ret == -1 && errno == ENOENT,
              "a retired dirfd cannot mutate the old or replacement group");
        close(old_fd);
    }
    expect_path_missing(CGROUP2_PATH "/view-slot/must-not-publish",
                        "the failed stale-dirfd mutation leaves the replacement unchanged");

    expect_rmdir_ok("/tmp/cg-alias/view-slot/new-child", "remove the replacement's child");
    expect_rmdir_ok(right, "remove the replacement");
    CHECK(umount(other) == 0, "unmount the second cgroup view");
    CHECK(rmdir(other) == 0, "remove the second mountpoint");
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
        char full[256];
        snprintf(full, sizeof(full), "%s/cgroup.procs", path);
        CHECK(stat(full, &st) == 0 && st.st_ino == entry->d_ino,
              "cgroup.procs readdir inode matches stat through a fresh parent lookup");
        seen = 1;
    }
    CHECK(seen, "cgroup.procs was enumerated");
    closedir(dir);
}

static void check_overlay_handle(const char *lower)
{
    char merged[] = "/tmp/cgroup-overlay-XXXXXX";
    CHECK(mkdtemp(merged) != NULL, "allocate overlay mountpoint");
    char options[256];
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

int main(void)
{
    TEST_START("cgroup-basic");

    expect_mkdir_errno("/sys", EEXIST,
                       "mkdir existing sysfs mount root fails with EEXIST");
    expect_mkdir_errno("/sys/fs", EEXIST,
                       "mkdir existing static sysfs directory fails with EEXIST");
    expect_mkdir_errno("/sys/fs/cgroup", EEXIST,
                       "mkdir existing sysfs cgroup mountpoint fails with EEXIST");

    check_mkdir(CGROUP2_PATH, "mkdir cgroup2 mountpoint");

    errno = 0;
    int ret = mount("none", CGROUP2_PATH, "cgroup2", 0, NULL);
    int mount_errno = errno;
    errno = mount_errno;
    CHECK(ret == 0, "mount cgroup2 succeeds");
    if (ret != 0) {
        printf("  OBSERVE | mount cgroup2 failed errno=%d (%s)\n",
               mount_errno, strerror(mount_errno));
        TEST_DONE();
    }

    expect_mkdir_errno(CGROUP2_PATH, EEXIST,
                       "mkdir cgroup2 mount root fails with EEXIST");

    char buf[4096];
    ssize_t nread = read_text_file(CGROUP2_PATH "/cgroup.procs", buf, sizeof(buf));
    CHECK(nread >= 0, "read root cgroup.procs");
    if (nread >= 0) {
        CHECK(buffer_contains_pid(buf, getpid()),
              "root cgroup.procs contains current process");
    }

    nread = read_text_file(CGROUP2_PATH "/cgroup.controllers", buf, sizeof(buf));
    CHECK(nread >= 0, "read root cgroup.controllers");
    if (nread >= 0) {
        CHECK(strstr(buf, "pids") != NULL,
              "root cgroup.controllers advertises the pids controller");
    }

    nread = read_text_file(CGROUP2_PATH "/cgroup.subtree_control", buf, sizeof(buf));
    CHECK(nread >= 0, "read root cgroup.subtree_control");
    if (nread >= 0) {
        CHECK(nread == 0, "root cgroup.subtree_control is initially empty");
    }

    expect_write_errno(CGROUP2_PATH "/cgroup.subtree_control", "+not-a-controller",
                       EINVAL, "unknown controller is rejected with EINVAL");

    expect_mkdir_ok(CGROUP2_PATH "/a", "mkdir child cgroup a succeeds");
    expect_path_exists(CGROUP2_PATH "/a", "child cgroup a exists");
    errno = 0;
    CHECK(syscall(SYS_unlinkat, AT_FDCWD, CGROUP2_PATH "/a", 0) == -1 && errno == EISDIR,
          "unlink cannot remove a cgroup directory");
    expect_rmdir_errno(CGROUP2_PATH "/a/cgroup.procs", ENOTDIR,
                       "rmdir cannot remove a cgroup control file");
    check_cgroup_handle(CGROUP2_PATH "/a");
    check_shared_cgroup_slot();
    check_control_inode(CGROUP2_PATH "/a");
    check_overlay_handle(CGROUP2_PATH "/a");
    expect_empty_file(CGROUP2_PATH "/a/cgroup.procs",
                      "child cgroup.procs is empty before migration exists");
    expect_empty_file(CGROUP2_PATH "/a/cgroup.controllers",
                      "child cgroup.controllers is empty before pids is enabled");
    expect_empty_file(CGROUP2_PATH "/a/cgroup.subtree_control",
                      "child cgroup.subtree_control is initially empty");
    expect_path_missing(CGROUP2_PATH "/a/pids.max",
                        "child pids.max is hidden before parent enables pids");
    expect_path_missing(CGROUP2_PATH "/a/pids.current",
                        "child pids.current is hidden before parent enables pids");
    expect_path_missing(CGROUP2_PATH "/a/pids.peak",
                        "child pids.peak is hidden before parent enables pids");
    expect_path_missing(CGROUP2_PATH "/a/pids.events",
                        "child pids.events is hidden before parent enables pids");
    expect_mkdir_errno(CGROUP2_PATH "/a", EEXIST,
                       "duplicate mkdir child cgroup fails with EEXIST");

    expect_mkdir_ok(CGROUP2_PATH "/a/b", "mkdir nested child cgroup succeeds");
    expect_rmdir_errno(CGROUP2_PATH "/a", ENOTEMPTY,
                       "rmdir cgroup with child fails with ENOTEMPTY");
    expect_path_exists(CGROUP2_PATH "/a", "parent cgroup remains after failed rmdir");
    expect_path_exists(CGROUP2_PATH "/a/b", "child cgroup remains after failed parent rmdir");
    expect_rmdir_ok(CGROUP2_PATH "/a/b", "rmdir empty nested cgroup succeeds");
    expect_path_missing(CGROUP2_PATH "/a/b", "removed nested cgroup is missing");
    expect_rmdir_ok(CGROUP2_PATH "/a", "rmdir empty child cgroup succeeds");
    expect_path_missing(CGROUP2_PATH "/a", "removed child cgroup is missing");

    expect_mkdir_ok(CGROUP2_PATH "/into",
                    "mkdir clone3 target cgroup succeeds");
    expect_clone_into_cgroup(CGROUP2_PATH "/into",
                             "clone3 CLONE_INTO_CGROUP starts child in target cgroup");
    expect_rmdir_ok(CGROUP2_PATH "/into",
                    "cleanup clone3 target cgroup succeeds after child exit");

    expect_mkdir_ok(CGROUP2_PATH "/cwd-cache", "mkdir cgroup for cwd cache regression");
    expect_chdir_ok(CGROUP2_PATH "/cwd-cache", "chdir into cgroup for cwd cache regression");
    expect_mkdir_ok("b", "relative mkdir child cgroup from cwd succeeds");
    expect_rmdir_ok(CGROUP2_PATH "/cwd-cache/b",
                    "absolute rmdir removes child created from cwd");
    expect_open_dir_errno("b", ENOENT,
                          "relative open after absolute rmdir does not return stale cgroup");
    expect_chdir_ok("/", "restore cwd after cwd cache regression");
    expect_rmdir_ok(CGROUP2_PATH "/cwd-cache", "cleanup cwd cache regression cgroup");

    expect_open_create_errno(CGROUP2_PATH "/user.file", EPERM,
                             "open O_CREAT regular file in cgroupfs fails with EPERM");
    expect_path_missing(CGROUP2_PATH "/user.file",
                        "failed open O_CREAT leaves no regular file");
    expect_link_errno(CGROUP2_PATH "/cgroup.procs", CGROUP2_PATH "/procs.link",
                      EPERM, "hard link in cgroupfs fails with EPERM");
    expect_path_missing(CGROUP2_PATH "/procs.link",
                        "failed hard link leaves no new path");
    expect_symlink_errno("x", CGROUP2_PATH "/sym", EPERM,
                         "symlink in cgroupfs fails with EPERM");
    expect_path_missing(CGROUP2_PATH "/sym", "failed symlink leaves no new path");

    expect_mkdir_ok(CGROUP2_PATH "/ren", "mkdir cgroup for rename negative test succeeds");
    expect_rename_errno(CGROUP2_PATH "/ren", CGROUP2_PATH "/renamed", EPERM,
                        "rename cgroup directory fails with EPERM");
    expect_path_exists(CGROUP2_PATH "/ren", "rename failure keeps original cgroup");
    expect_path_missing(CGROUP2_PATH "/renamed", "rename failure leaves destination missing");
    expect_rmdir_ok(CGROUP2_PATH "/ren", "cleanup rename negative test cgroup");

    check_mkdir(CGROUP_V1_PATH, "mkdir cgroup v1 mountpoint");

    errno = 0;
    ret = mount("none", CGROUP_V1_PATH, "cgroup", 0, NULL);
    int v1_errno = errno;
    errno = v1_errno;
    CHECK(ret == -1 && v1_errno == ENODEV, "mount cgroup v1 fails with ENODEV");

    TEST_DONE();
}
