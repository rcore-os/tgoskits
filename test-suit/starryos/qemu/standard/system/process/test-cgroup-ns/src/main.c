#define _GNU_SOURCE

#include "../../../../../../common/include/test_framework.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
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

#define CLONE_NEWCGROUP 0x02000000
#define STACK_SIZE (1024 * 1024)

static char global_mount[256];
static char view_mount[256];
static char lifetime_mount[256];
static char owned_group[512];
static char original_membership[PATH_MAX];
static char original_procs[PATH_MAX + sizeof("/cgroup.procs") + sizeof(global_mount)];

static pid_t active_child;
static int root_nsfd = -1;
static int parent_nsfd = -1;
static int lifetime_nsfd = -1;
static int lifetime_mounted, lifetime_child_started;
static struct stat lifetime_underlay;
static int lifetime_ready_pipe[2] = {-1, -1};
static int lifetime_exit_pipe[2] = {-1, -1};
static int global_dir, global_mounted, view_dir, view_mounted, lifetime_dir;
static int owned, created_parent, created_child, created_sibling, created_lifetime;
static int moved, switched_namespace;

static const char *path_with_suffix(char out[PATH_MAX], const char *base, const char *suffix)
{
    snprintf(out, PATH_MAX, "%s%s", base, suffix);
    return out;
}

#define GROUP(suffix) path_with_suffix((char[PATH_MAX]){0}, owned_group, suffix)
#define VIEW(suffix) path_with_suffix((char[PATH_MAX]){0}, view_mount, suffix)
#define LIFETIME(suffix) path_with_suffix((char[PATH_MAX]){0}, lifetime_mount, suffix)

#define FSOPEN_CLOEXEC 0x00000001
#define FSCONFIG_CMD_CREATE 6
#define FSMOUNT_CLOEXEC 0x00000001
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004
#ifndef SYS_openat2
#define SYS_openat2 437
#endif
#define RESOLVE_IN_ROOT 0x10

/* Linux openat2 ABI; the minimal guest sysroot has no linux/openat2.h. */
struct raw_open_how {
    uint64_t flags;
    uint64_t mode;
    uint64_t resolve;
};

struct clone_check {
    unsigned long long parent_ns_id;
    const char *expected_path;
};

/* fsopen captures the hierarchy root. CREATE in a temporary cgroup
 * namespace must not publish mount options to the global hierarchy. In
 * particular a legacy mount from the initial namespace would clear nsdelegate
 * and could hide a broken suite baseline. */
static int mount_cgroup_view(const char *path, int nsfd)
{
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
    switched_namespace = restored != 0;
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
    errno = saved_errno;
    return result;
}

static int fail(const char *operation)
{
    CHECK(0, operation);
    return -1;
}

static int create_dir(const char *path, int *created)
{
    if (mkdir(path, 0755) != 0)
        return fail(path);
    *created = 1;
    return 0;
}

static ssize_t read_text_fd(int fd, char *buf, size_t capacity)
{
    if (capacity < 2) {
        errno = EINVAL;
        return -1;
    }

    ssize_t size = read(fd, buf, capacity - 1);
    if (size >= 0) {
        buf[size] = '\0';
    }
    return size;
}

static ssize_t read_text_file(const char *path, char *buf, size_t capacity)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }

    ssize_t size = read_text_fd(fd, buf, capacity);
    int saved_errno = errno;
    CHECK_CLEANUP(close(fd) == 0, "close cgroup read descriptor");
    errno = saved_errno;
    return size;
}

static int expect_proc_path(const char *expected)
{
    char content[PATH_MAX];
    if (read_text_file("/proc/self/cgroup", content, sizeof(content)) < 0)
        return fail("read /proc/self/cgroup");
    if (strcmp(content, expected) != 0) {
        fprintf(stderr, "FAIL: /proc/self/cgroup contains %s, expected %s", content, expected);
        errno = 0;
        return fail("compare cgroup membership in the current namespace");
    }
    printf("PASS: /proc/self/cgroup is %s", expected);
    return 0;
}

static int text_contains_pid(const char *content, pid_t pid)
{
    const char *cursor = content;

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

static int expect_pid_membership(const char *path, pid_t pid, int present)
{
    char content[4096];
    if (read_text_file(path, content, sizeof(content)) < 0)
        return fail(path);
    int matches = text_contains_pid(content, pid) == present;
    CHECK(matches, present ? "cgroup.procs contains expected pid"
                           : "cgroup.procs excludes migrated pid");
    return matches ? 0 : -1;
}

static int write_pid(const char *procs_path, pid_t pid)
{
    char pid_text[32];
    int length = snprintf(pid_text, sizeof(pid_text), "%d\n", pid);
    int fd = open(procs_path, O_WRONLY);
    if (fd < 0)
        return -1;
    ssize_t written = write(fd, pid_text, (size_t)length);
    int saved = errno;
    CHECK_CLEANUP(close(fd) == 0, "close cgroup.procs descriptor");
    if (written != length) {
        errno = written < 0 ? saved : EIO;
        return -1;
    }
    return 0;
}

static void cleanup_fd(int *fd, const char *message)
{
    if (*fd >= 0) {
        CHECK_CLEANUP(close(*fd) == 0, message);
        *fd = -1;
    }
}

static pid_t reap(pid_t pid, int *status)
{
    pid_t waited;
    do {
        waited = waitpid(pid, status, 0);
    } while (waited < 0 && errno == EINTR);
    if (waited == pid)
        active_child = 0;
    return waited;
}

static void check_child_cleanup(int status)
{
    errno = 0;
    if (WIFEXITED(status) && WEXITSTATUS(status) == STARRY_TEST_STATUS_CLEANUP_FAILED)
        CHECK_CLEANUP(0, "cgroup namespace test child failed to release a resource");
}

static int read_namespace_stat(struct stat *st)
{
    int fd = open("/proc/self/ns/cgroup", O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    int result = fstat(fd, st);
    int saved_errno = errno;
    CHECK_CLEANUP(close(fd) == 0, "close current cgroup namespace descriptor");
    errno = saved_errno;
    return result;
}

static void cleanup(void)
{
    if (active_child > 0) {
        int stopped = kill(active_child, SIGKILL) == 0 || errno == ESRCH;
        CHECK_CLEANUP(stopped, "stop the outstanding cgroup test child");
        if (stopped) {
            int status = 0;
            pid_t child = active_child;
            pid_t waited = reap(child, &status);
            CHECK_CLEANUP(waited == child, "reap the outstanding cgroup test child");
            if (waited == child)
                check_child_cleanup(status);
        }
    }

    if (switched_namespace) {
        CHECK_CLEANUP(setns(root_nsfd, CLONE_NEWCGROUP) == 0, "restore original cgroup namespace");
        struct stat saved, restored;
        errno = 0;
        CHECK_CLEANUP(fstat(root_nsfd, &saved) == 0 && read_namespace_stat(&restored) == 0 &&
                      saved.st_dev == restored.st_dev && saved.st_ino == restored.st_ino,
                      "read back original cgroup namespace");
    }
    cleanup_fd(&lifetime_nsfd, "close lifetime namespace descriptor");
    if (lifetime_dir) {
        /* The child can die after move_mount and before signaling readiness.
         * Only treat the view as absent when the original underlay is visible. */
        struct stat current;
        int attached = lifetime_mounted;
        if (!attached && lifetime_child_started) {
            int status = stat(lifetime_mount, &current);
            CHECK_CLEANUP(status == 0, "inspect lifetime mountpoint after child exit");
            attached = status != 0 || current.st_dev != lifetime_underlay.st_dev ||
                       current.st_ino != lifetime_underlay.st_ino;
        }
        if (attached)
            CHECK_CLEANUP(umount(lifetime_mount) == 0, "unmount remaining private lifetime view");
        CHECK_CLEANUP(rmdir(lifetime_mount) == 0, "remove private lifetime mountpoint");
    }
    cleanup_fd(&lifetime_exit_pipe[1], "close lifetime release writer on cleanup");
    cleanup_fd(&lifetime_exit_pipe[0], "close lifetime release reader on cleanup");
    cleanup_fd(&lifetime_ready_pipe[1], "close lifetime readiness writer on cleanup");
    cleanup_fd(&lifetime_ready_pipe[0], "close lifetime readiness reader on cleanup");

    if (view_mounted)
        CHECK_CLEANUP(umount(view_mount) == 0, "unmount private namespace-rooted cgroup view");
    if (view_dir)
        CHECK_CLEANUP(rmdir(view_mount) == 0, "remove private namespace view mountpoint");
    cleanup_fd(&parent_nsfd, "close parent namespace descriptor");

    if (moved) {
        char current[PATH_MAX];
        CHECK_CLEANUP(write_pid(original_procs, 0) == 0, "restore original cgroup membership");
        errno = 0;
        CHECK_CLEANUP(read_text_file("/proc/self/cgroup", current, sizeof(current)) >= 0 &&
                      strcmp(current, original_membership) == 0, "read back original cgroup membership");
    }
    if (created_lifetime)
        CHECK_CLEANUP(rmdir(GROUP("/lifetime")) == 0, "remove lifetime cgroup during cleanup");
    if (created_sibling)
        CHECK_CLEANUP(rmdir(GROUP("/sibling")) == 0, "remove owned sibling cgroup");
    if (created_child)
        CHECK_CLEANUP(rmdir(GROUP("/parent/child")) == 0, "remove owned child cgroup");
    if (created_parent)
        CHECK_CLEANUP(rmdir(GROUP("/parent")) == 0, "remove owned parent cgroup");
    if (owned)
        CHECK_CLEANUP(rmdir(owned_group) == 0, "remove owned cgroup subtree");
    if (global_mounted)
        CHECK_CLEANUP(umount(global_mount) == 0, "unmount private global cgroup view");
    if (global_dir)
        CHECK_CLEANUP(rmdir(global_mount) == 0, "remove private global cgroup mountpoint");
    cleanup_fd(&root_nsfd, "close original namespace descriptor");
}

static int get_ns_id(unsigned long long *id)
{
    struct stat st;
    if (read_namespace_stat(&st) != 0)
        return fail("query /proc/self/ns/cgroup identity");
    *id = (unsigned long long)st.st_ino;
    return 0;
}

static int wait_child_ok(pid_t pid)
{
    int status = 0;
    pid_t waited = reap(pid, &status);
    CHECK_CLEANUP(waited == pid, "reap cgroup namespace test child");
    if (waited == pid)
        check_child_cleanup(status);
    int ok = waited == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0;
    CHECK(ok, "child exited successfully");
    return ok ? 0 : -1;
}

static int clone_child(void *argument)
{
    const struct clone_check *check = argument;
    unsigned long long child_ns_id;
    if (get_ns_id(&child_ns_id) != 0)
        _exit(1);
    if (child_ns_id == check->parent_ns_id) {
        fail("clone child shares parent cgroup namespace");
        _exit(1);
    }
    int result = expect_proc_path(check->expected_path);
    _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : result != 0);
}

static int test_fork_and_clone(unsigned long long namespace_id)
{
    pid_t pid = fork();
    if (pid < 0)
        return fail("fork");
    if (pid == 0) {
        unsigned long long child_ns_id;
        if (get_ns_id(&child_ns_id) != 0)
            _exit(1);
        if (child_ns_id != namespace_id) {
            fail("normal fork changed cgroup namespace");
            _exit(1);
        }
        int result = expect_proc_path("0::/\n");
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : result != 0);
    }
    active_child = pid;
    if (wait_child_ok(pid) != 0)
        return -1;

    char *stack = malloc(STACK_SIZE);
    if (stack == NULL)
        return fail("malloc clone stack");
    struct clone_check check = {
        .parent_ns_id = namespace_id,
        .expected_path = "0::/\n",
    };
    pid = clone(clone_child, stack + STACK_SIZE, CLONE_NEWCGROUP | SIGCHLD, &check);
    int result;
    if (pid < 0) {
        result = fail("clone(CLONE_NEWCGROUP)");
    } else {
        active_child = pid;
        result = wait_child_ok(pid);
    }
    free(stack);
    return result;
}

static int test_descendant_view(void)
{
    pid_t pid = fork();
    if (pid < 0)
        return fail("fork descendant");
    if (pid == 0) {
        if (write_pid(GROUP("/parent/child/cgroup.procs"), getpid()) != 0) {
            fail("migrate descendant to owned child cgroup");
            _exit(1);
        }
        int result = expect_proc_path("0::/child\n");
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : result != 0);
    }
    active_child = pid;
    return wait_child_ok(pid);
}

static int expect_filesystem_root_dotdot(void)
{
    struct stat root;
    if (stat(view_mount, &root) != 0)
        return fail("stat namespace-rooted cgroup mount");
    DIR *dir = opendir(view_mount);
    if (dir == NULL)
        return fail("open namespace-rooted cgroup directory stream");

    /* Read the filesystem's ".." entry without asking VFS to walk out of
     * the mount. A dirent has only an inode number; the stream identifies
     * the filesystem device to which that inode belongs. */
    struct stat stream;
    int stat_ok = fstat(dirfd(dir), &stream) == 0;
    int matches = 0;
    errno = 0;
    struct dirent *entry;
    while ((entry = readdir(dir)) != NULL) {
        if (strcmp(entry->d_name, "..") == 0) {
            matches = stat_ok && stream.st_dev == root.st_dev && entry->d_ino == root.st_ino;
            break;
        }
    }
    int read_errno = entry == NULL ? errno : 0;
    CHECK_CLEANUP(closedir(dir) == 0, "close namespace-rooted cgroup directory stream");
    if (read_errno != 0) {
        errno = read_errno;
        return fail("read cgroup directory entries");
    }
    CHECK(matches, "cgroup filesystem dotdot identifies the namespace root itself");
    return matches && !__cleanup_failure ? 0 : -1;
}

static int test_mount_view(void)
{
    if (create_dir(view_mount, &view_dir) != 0)
        return -1;
    if (mount("none", view_mount, "cgroup2", 0, NULL) != 0)
        return fail("mount namespace-rooted cgroup view");
    view_mounted = 1;

    struct stat root;
    struct stat parent;
    CHECK(stat(VIEW("/child"), &root) == 0,
                 "namespace-rooted mount exposes descendants");
    CHECK(stat(VIEW("/sibling"), &root) == -1 && errno == ENOENT,
                 "namespace-rooted mount hides global siblings");
    /* A cgroup namespace roots the mounted hierarchy, not VFS pathname
     * resolution. Unscoped ".." at a mount root leads to its attachment
     * directory's parent in the workspace, never to a global cgroup parent. */
    struct stat workspace;
    if (stat(getenv("STARRY_TEST_TMPDIR"), &workspace) != 0 ||
        stat(VIEW("/.."), &parent) != 0)
        return fail("stat workspace and parent of the cgroup mount");
    CHECK(workspace.st_dev == parent.st_dev && workspace.st_ino == parent.st_ino,
                 "unscoped dotdot returns to the workspace, not the global cgroup hierarchy");

    /* Make the namespace-rooted mount the lookup root for the containment
     * check. Descend into a real child, return to the root and try to ascend
     * once more; the final directory must be the original cgroup mount root. */
    int rootfd = open(view_mount, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (rootfd < 0)
        return fail("open namespace-rooted cgroup mount");
    const struct raw_open_how how = {
        .flags = O_PATH | O_DIRECTORY | O_CLOEXEC,
        .resolve = RESOLVE_IN_ROOT,
    };
    int parentfd = syscall(SYS_openat2, rootfd, "child/../..", &how, sizeof(how));
    if (parentfd < 0) {
        int saved = errno;
        cleanup_fd(&rootfd, "close namespace-rooted cgroup mount descriptor");
        errno = saved;
        return fail("resolve dotdot within the cgroup lookup root");
    }
    int stat_ok = fstat(rootfd, &root) == 0 && fstat(parentfd, &parent) == 0;
    cleanup_fd(&parentfd, "close confined dotdot descriptor");
    cleanup_fd(&rootfd, "close namespace-rooted cgroup mount descriptor");
    CHECK(stat_ok && root.st_dev == parent.st_dev && root.st_ino == parent.st_ino,
                 "dotdot at the cgroup lookup root cannot escape");
    return expect_filesystem_root_dotdot();
}

static int test_setns_preserves_membership(int parent_nsfd)
{
    if (write_pid(GROUP("/parent/child/cgroup.procs"), getpid()) != 0)
        return fail("migrate to owned child cgroup");
    if (expect_proc_path("0::/child\n") != 0)
        return -1;

    int procfd = open("/proc/self/cgroup", O_RDONLY);
    if (procfd < 0)
        return fail("open /proc/self/cgroup");
    int result = -1;
    if (unshare(CLONE_NEWCGROUP) != 0) {
        fail("unshare child-root cgroup namespace");
        goto cleanup;
    }
    if (expect_proc_path("0::/\n") != 0)
        goto cleanup;
    if (setns(parent_nsfd, CLONE_NEWCGROUP) != 0) {
        fail("setns parent cgroup namespace");
        goto cleanup;
    }
    if (expect_proc_path("0::/child\n") != 0 ||
        expect_pid_membership(GROUP("/parent/child/cgroup.procs"), getpid(), 1) != 0)
        goto cleanup;

    char content[PATH_MAX];
    if (read_text_fd(procfd, content, sizeof(content)) < 0) {
        fail("read opened /proc/self/cgroup");
        goto cleanup;
    }
    int matches = strcmp(content, "0::/child\n") == 0;
    CHECK(matches, "proc cgroup read uses namespace active at read time");
    result = matches ? 0 : -1;
cleanup:
    cleanup_fd(&procfd, "close /proc/self/cgroup descriptor");
    return result;
}

static int run_lifetime_child(int restore_nsfd)
{
    close(lifetime_ready_pipe[0]);
    close(lifetime_exit_pipe[1]);
    /* Place the child in the sibling lifetime group from the original
     * namespace. This setup does not test delegation. */
    if (setns(root_nsfd, CLONE_NEWCGROUP) != 0)
        return fail("enter original cgroup namespace for lifetime setup");
    if (write_pid(GROUP("/lifetime/cgroup.procs"), getpid()) != 0)
        return fail("migrate lifetime child to the owned cgroup");
    if (unshare(CLONE_NEWCGROUP) != 0) {
        return fail("unshare lifetime cgroup namespace");
    }
    int own_nsfd = open("/proc/self/ns/cgroup", O_RDONLY | O_CLOEXEC);
    if (own_nsfd < 0) {
        return fail("open own cgroup namespace");
    }
    int fsfd = syscall(SYS_fsopen, "cgroup2", FSOPEN_CLOEXEC);
    if (fsfd < 0) {
        return fail("fsopen cgroup2");
    }
    if (setns(restore_nsfd, CLONE_NEWCGROUP) != 0) {
        return fail("switch namespace before cgroup2 CREATE");
    }
    if (syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) != 0) {
        return fail("fsconfig CREATE cgroup2");
    }
    int mfd = syscall(SYS_fsmount, fsfd, FSMOUNT_CLOEXEC, 0);
    if (mfd < 0) {
        return fail("fsmount cgroup2");
    }
    close(fsfd);
    if (syscall(SYS_move_mount, mfd, "", AT_FDCWD, lifetime_mount,
                MOVE_MOUNT_F_EMPTY_PATH) != 0) {
        return fail("move_mount cgroup2");
    }
    close(mfd);
    if (setns(own_nsfd, CLONE_NEWCGROUP) != 0) {
        return fail("restore lifetime cgroup namespace");
    }
    close(own_nsfd);
    if (expect_proc_path("0::/\n") != 0 || __cleanup_failure)
        return -1;
    if (write(lifetime_ready_pipe[1], "R", 1) != 1) {
        return fail("signal lifetime ready");
    }
    close(lifetime_ready_pipe[1]);
    char release;
    if (read(lifetime_exit_pipe[0], &release, 1) != 1 || release != 'X') {
        return fail("wait lifetime release");
    }
    close(lifetime_exit_pipe[0]);
    return __cleanup_failure ? -1 : 0;
}

static int test_namespace_and_mount_lifetime(int restore_nsfd)
{
    if (pipe(lifetime_ready_pipe) != 0 || pipe(lifetime_exit_pipe) != 0)
        return fail("create lifetime synchronization pipes");

    if (create_dir(lifetime_mount, &lifetime_dir) != 0)
        return -1;
    if (stat(lifetime_mount, &lifetime_underlay) != 0)
        return fail("snapshot lifetime mountpoint before child attaches a view");
    pid_t pid = fork();
    if (pid < 0)
        return fail("fork lifetime");
    if (pid == 0) {
        int result = run_lifetime_child(restore_nsfd);
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : result != 0);
    }

    active_child = pid;
    lifetime_child_started = 1;
    cleanup_fd(&lifetime_ready_pipe[1], "close parent's copy of lifetime readiness writer");
    cleanup_fd(&lifetime_exit_pipe[0], "close parent's copy of lifetime release reader");
    if (__cleanup_failure)
        return -1;
    char ready;
    if (read(lifetime_ready_pipe[0], &ready, 1) != 1 || ready != 'R') {
        return fail("read lifetime ready");
    }
    lifetime_mounted = 1;
    cleanup_fd(&lifetime_ready_pipe[0], "close lifetime readiness reader");
    if (expect_pid_membership(LIFETIME("/cgroup.procs"), pid, 1) != 0)
        return -1;

    char namespace_path[64];
    if (snprintf(namespace_path, sizeof(namespace_path),
                 "/proc/%d/ns/cgroup", pid) >= (int)sizeof(namespace_path)) {
        return fail("namespace path overflow");
    }
    lifetime_nsfd = open(namespace_path, O_RDONLY);
    if (lifetime_nsfd < 0) {
        return fail("open child cgroup namespace");
    }

    ssize_t released = write(lifetime_exit_pipe[1], "X", 1);
    CHECK_CLEANUP(released == 1, "release lifetime child");
    if (released != 1)
        return -1;
    cleanup_fd(&lifetime_exit_pipe[1], "close lifetime release writer");
    if (wait_child_ok(pid) != 0 || expect_pid_membership(LIFETIME("/cgroup.procs"), pid, 0) != 0)
        return -1;
    if (setns(lifetime_nsfd, CLONE_NEWCGROUP) != 0) {
        return fail("setns exited child cgroup namespace");
    }
    if (expect_proc_path("0::/../parent/child\n") != 0)
        return -1;
    int restored = setns(restore_nsfd, CLONE_NEWCGROUP);
    CHECK_CLEANUP(restored == 0, "restore parent cgroup namespace after joining the lifetime namespace");
    if (restored != 0)
        return -1;

    errno = 0;
    int removed = rmdir(GROUP("/lifetime"));
    int pinned = removed == -1 && errno == EBUSY;
    if (removed == 0)
        created_lifetime = 0;
    CHECK(pinned, "namespace fd and mount pin cgroup root");
    if (!pinned)
        return -1;
    cleanup_fd(&lifetime_nsfd, "close lifetime namespace descriptor");
    if (__cleanup_failure)
        return -1;
    errno = 0;
    removed = rmdir(GROUP("/lifetime"));
    pinned = removed == -1 && errno == EBUSY;
    if (removed == 0)
        created_lifetime = 0;
    CHECK(pinned, "live mount keeps cgroup root pinned");
    if (!pinned)
        return -1;

    int unmounted = umount2(lifetime_mount, 0) == 0;
    CHECK_CLEANUP(unmounted, "unmount lifetime cgroup2");
    if (!unmounted)
        return -1;
    lifetime_mounted = 0;
    removed = rmdir(lifetime_mount);
    CHECK_CLEANUP(removed == 0, "remove private lifetime mountpoint");
    if (removed != 0)
        return -1;
    lifetime_dir = 0;

    removed = rmdir(GROUP("/lifetime"));
    CHECK_CLEANUP(removed == 0, "final close and unmount release the owned lifetime cgroup root");
    if (removed != 0)
        return -1;
    created_lifetime = 0;
    return 0;
}

int main(void)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    TEST_START("test-cgroup-ns");
    char init_group[PATH_MAX];
    int init_ok = read_text_file("/proc/1/cgroup", init_group, sizeof(init_group)) > 0;
    CHECK(init_ok, "namespace init has a readable cgroup entry");
    if (!init_ok)
        goto out;

    int resolved = test_workspace_path(global_mount, sizeof(global_mount), "global") == 0 &&
                   test_workspace_path(view_mount, sizeof(view_mount), "view") == 0 &&
                   test_workspace_path(lifetime_mount, sizeof(lifetime_mount), "lifetime") == 0;
    CHECK(resolved, "resolve private cgroup mountpoints");
    if (!resolved)
        goto out;
    const char *name = strrchr(getenv("STARRY_TEST_TMPDIR"), '/') + 1;
    snprintf(owned_group, sizeof(owned_group), "%s/%s", global_mount, name);
    ssize_t len = read_text_file("/proc/self/cgroup", original_membership,
                                 sizeof(original_membership));
    int saved = len > 4 && len < (ssize_t)sizeof(original_membership) - 1 &&
                strncmp(original_membership, "0::/", 4) == 0 &&
                strchr(original_membership, '\n') == original_membership + len - 1;
    CHECK(saved, "save original cgroup membership");
    if (!saved)
        goto out;
    snprintf(original_procs, sizeof(original_procs), "%s%.*s/cgroup.procs",
             global_mount, len == 5 ? 0 : (int)len - 4, original_membership + 3);

    if (signal(SIGPIPE, SIG_IGN) == SIG_ERR) {
        fail("ignore SIGPIPE so child failure can be reported and cleaned up");
        goto out;
    }
    root_nsfd = open("/proc/self/ns/cgroup", O_RDONLY | O_CLOEXEC);
    if (root_nsfd < 0) {
        fail("save original cgroup namespace");
        goto out;
    }
    if (create_dir(global_mount, &global_dir) != 0)
        goto out;
    global_mounted = mount_cgroup_view(global_mount, root_nsfd) == 0;
    CHECK(global_mounted, "mount global cgroup view without publishing mount options");
    if (!global_mounted || __cleanup_failure)
        goto out;
    /* A runner hard timeout cannot execute this case's cleanup. */
    if (create_dir(owned_group, &owned) != 0 ||
        create_dir(GROUP("/parent"), &created_parent) != 0 ||
        create_dir(GROUP("/parent/child"), &created_child) != 0 ||
        create_dir(GROUP("/sibling"), &created_sibling) != 0 ||
        create_dir(GROUP("/lifetime"), &created_lifetime) != 0)
        goto out;

    pid_t self = getpid();
    moved = write_pid(GROUP("/parent/cgroup.procs"), self) == 0;
    CHECK(moved, "migrate to owned parent cgroup");
    if (!moved || expect_pid_membership(GROUP("/parent/cgroup.procs"), self, 1) != 0 ||
        expect_pid_membership(original_procs, self, 0) != 0)
        goto out;

    unsigned long long root_namespace_id, parent_namespace_id;
    if (get_ns_id(&root_namespace_id) != 0)
        goto out;
    if (unshare(CLONE_NEWCGROUP) != 0) {
        fail("unshare(CLONE_NEWCGROUP)");
        goto out;
    }
    switched_namespace = 1;
    if (get_ns_id(&parent_namespace_id) != 0)
        goto out;
    int distinct = parent_namespace_id != root_namespace_id;
    CHECK(distinct, "unshare creates a distinct cgroup namespace");
    if (!distinct || expect_proc_path("0::/\n") != 0)
        goto out;

    parent_nsfd = open("/proc/self/ns/cgroup", O_RDONLY);
    if (parent_nsfd < 0) {
        fail("open parent cgroup namespace");
        goto out;
    }

    if (test_fork_and_clone(parent_namespace_id) != 0 ||
        test_descendant_view() != 0 || test_mount_view() != 0 ||
        test_setns_preserves_membership(parent_nsfd) != 0 || __fail)
        goto out;
    test_namespace_and_mount_lifetime(parent_nsfd);

out:
    cleanup();
    if (__fail == 0)
        printf("TEST_CGROUP_NS_PASSED\n");
    TEST_DONE();
}
