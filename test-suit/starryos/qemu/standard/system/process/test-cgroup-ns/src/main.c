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

static pid_t owner;
static pid_t active_child;
static int root_nsfd = -1;
static int parent_nsfd = -1;
static int lifetime_nsfd = -1;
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

static void fail(const char *operation)
{
    fprintf(stderr, "FAIL: %s: errno=%d (%s)\n", operation, errno,
            strerror(errno));
    exit(1);
}

static void fail_message(const char *message)
{
    fprintf(stderr, "FAIL: %s\n", message);
    exit(1);
}

static void require_true(int condition, const char *message)
{
    if (!condition) {
        fail_message(message);
    }
    printf("PASS: %s\n", message);
}

static void create_dir(const char *path, int *created)
{
    if (mkdir(path, 0755) != 0)
        fail(path);
    *created = 1;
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
    close(fd);
    errno = saved_errno;
    return size;
}

static void expect_text(const char *path, const char *expected)
{
    char content[PATH_MAX];
    if (read_text_file(path, content, sizeof(content)) < 0) {
        fail(path);
    }
    if (strcmp(content, expected) != 0) {
        fprintf(stderr, "FAIL: %s contains %s, expected %s", path, content,
                expected);
        exit(1);
    }
}

static void expect_proc_path(const char *expected)
{
    expect_text("/proc/self/cgroup", expected);
    printf("PASS: /proc/self/cgroup is %s", expected);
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

static void expect_pid_membership(const char *path, pid_t pid, int present)
{
    char content[4096];
    if (read_text_file(path, content, sizeof(content)) < 0) {
        fail(path);
    }
    require_true(text_contains_pid(content, pid) == present,
                 present ? "cgroup.procs contains expected pid"
                         : "cgroup.procs excludes migrated pid");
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
    int closed = close(fd);
    if (written != length) {
        errno = written < 0 ? saved : EIO;
        return -1;
    }
    return closed;
}

static void move_pid(const char *procs_path, pid_t pid)
{
    if (write_pid(procs_path, pid) != 0)
        fail(procs_path);
}

static void cleanup_fd(int *fd, const char *message)
{
    if (*fd >= 0) {
        CHECK(close(*fd) == 0, message);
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

static void cleanup(void)
{
    if (getpid() != owner)
        return;

    cleanup_fd(&lifetime_exit_pipe[1], "close lifetime release writer on cleanup");
    cleanup_fd(&lifetime_exit_pipe[0], "close lifetime release reader on cleanup");
    cleanup_fd(&lifetime_ready_pipe[1], "close lifetime readiness writer on cleanup");
    cleanup_fd(&lifetime_ready_pipe[0], "close lifetime readiness reader on cleanup");

    if (active_child > 0) {
        CHECK(kill(active_child, SIGKILL) == 0 || errno == ESRCH,
              "stop the outstanding cgroup test child");
        pid_t child = active_child;
        CHECK(reap(child, NULL) == child, "reap the outstanding cgroup test child");
    }

    if (switched_namespace) {
        CHECK(setns(root_nsfd, CLONE_NEWCGROUP) == 0, "restore original cgroup namespace");
        switched_namespace = 0;
    }
    cleanup_fd(&lifetime_nsfd, "close lifetime namespace descriptor");
    cleanup_fd(&parent_nsfd, "close parent namespace descriptor");
    cleanup_fd(&root_nsfd, "close original namespace descriptor");

    if (lifetime_dir) {
        /* The child can die after move_mount and before signaling readiness. */
        int ret = umount(lifetime_mount);
        if (ret != 0)
            CHECK(errno == EINVAL, "unmount any remaining private lifetime view");
        CHECK(rmdir(lifetime_mount) == 0, "remove private lifetime mountpoint");
        lifetime_dir = 0;
    }
    if (view_mounted) {
        CHECK(umount(view_mount) == 0, "unmount private namespace-rooted cgroup view");
        view_mounted = 0;
    }
    if (view_dir) {
        CHECK(rmdir(view_mount) == 0, "remove private namespace view mountpoint");
        view_dir = 0;
    }

    if (moved) {
        char current[PATH_MAX];
        CHECK(write_pid(original_procs, 0) == 0, "restore original cgroup membership");
        CHECK(read_text_file("/proc/self/cgroup", current, sizeof(current)) >= 0 &&
              strcmp(current, original_membership) == 0, "read back original cgroup membership");
        moved = 0;
    }
    if (created_lifetime)
        CHECK(rmdir(GROUP("/lifetime")) == 0, "remove lifetime cgroup during cleanup");
    if (created_sibling)
        CHECK(rmdir(GROUP("/sibling")) == 0, "remove owned sibling cgroup");
    if (created_child)
        CHECK(rmdir(GROUP("/parent/child")) == 0, "remove owned child cgroup");
    if (created_parent)
        CHECK(rmdir(GROUP("/parent")) == 0, "remove owned parent cgroup");
    if (owned)
        CHECK(rmdir(owned_group) == 0, "remove owned cgroup subtree");
    if (global_mounted)
        CHECK(umount(global_mount) == 0, "unmount private global cgroup view");
    if (global_dir)
        CHECK(rmdir(global_mount) == 0, "remove private global cgroup mountpoint");
    owner = 0;
}

static unsigned long long get_ns_id(const char *path)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        fail(path);
    }
    struct stat st;
    if (fstat(fd, &st) != 0) {
        close(fd);
        fail(path);
    }
    close(fd);
    return (unsigned long long)st.st_ino;
}

static void wait_child_ok(pid_t pid)
{
    int status = 0;
    if (reap(pid, &status) != pid) {
        fail("waitpid");
    }
    require_true(WIFEXITED(status) && WEXITSTATUS(status) == 0,
                 "child exited successfully");
}

static int clone_child(void *argument)
{
    const struct clone_check *check = argument;
    unsigned long long child_ns_id = get_ns_id("/proc/self/ns/cgroup");

    if (child_ns_id == check->parent_ns_id) {
        fprintf(stderr, "FAIL: clone child shares parent cgroup namespace\n");
        _exit(1);
    }
    expect_proc_path(check->expected_path);
    _exit(0);
}

static void test_fork_and_clone(unsigned long long namespace_id)
{
    pid_t pid = fork();
    if (pid < 0) {
        fail("fork");
    }
    if (pid == 0) {
        if (get_ns_id("/proc/self/ns/cgroup") != namespace_id) {
            fprintf(stderr, "FAIL: normal fork changed cgroup namespace\n");
            _exit(1);
        }
        expect_proc_path("0::/\n");
        _exit(0);
    }
    active_child = pid;
    wait_child_ok(pid);

    char *stack = malloc(STACK_SIZE);
    if (stack == NULL) {
        fail("malloc clone stack");
    }
    struct clone_check check = {
        .parent_ns_id = namespace_id,
        .expected_path = "0::/\n",
    };
    pid = clone(clone_child, stack + STACK_SIZE, CLONE_NEWCGROUP | SIGCHLD,
                &check);
    if (pid < 0) {
        free(stack);
        fail("clone(CLONE_NEWCGROUP)");
    }
    active_child = pid;
    wait_child_ok(pid);
    free(stack);
}

static void test_descendant_view(void)
{
    pid_t pid = fork();
    if (pid < 0) {
        fail("fork descendant");
    }
    if (pid == 0) {
        move_pid(GROUP("/parent/child/cgroup.procs"), getpid());
        expect_proc_path("0::/child\n");
        _exit(0);
    }
    active_child = pid;
    wait_child_ok(pid);
}

static void expect_filesystem_root_dotdot(void)
{
    struct stat root;
    if (stat(view_mount, &root) != 0)
        fail("stat namespace-rooted cgroup mount");
    DIR *dir = opendir(view_mount);
    if (dir == NULL)
        fail("open namespace-rooted cgroup directory stream");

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
    int closed = closedir(dir);
    if (read_errno != 0) {
        errno = read_errno;
        fail("read cgroup directory entries");
    }
    require_true(closed == 0, "close namespace-rooted cgroup directory stream");
    require_true(matches, "cgroup filesystem dotdot identifies the namespace root itself");
}

static void test_mount_view(void)
{
    create_dir(view_mount, &view_dir);
    if (mount("none", view_mount, "cgroup2", 0, NULL) != 0)
        fail("mount namespace-rooted cgroup view");
    view_mounted = 1;

    struct stat root;
    struct stat parent;
    require_true(stat(VIEW("/child"), &root) == 0,
                 "namespace-rooted mount exposes descendants");
    require_true(stat(VIEW("/sibling"), &root) == -1 && errno == ENOENT,
                 "namespace-rooted mount hides global siblings");
    /* A cgroup namespace roots the mounted hierarchy, not VFS pathname
     * resolution. Unscoped ".." at a mount root leads to its attachment
     * directory's parent in the workspace, never to a global cgroup parent. */
    struct stat workspace;
    if (stat(getenv("STARRY_TEST_TMPDIR"), &workspace) != 0 ||
        stat(VIEW("/.."), &parent) != 0)
        fail("stat workspace and parent of the cgroup mount");
    require_true(workspace.st_dev == parent.st_dev && workspace.st_ino == parent.st_ino,
                 "unscoped dotdot returns to the workspace, not the global cgroup hierarchy");

    /* Make the namespace-rooted mount the lookup root for the containment
     * check. Descend into a real child, return to the root and try to ascend
     * once more; the final directory must be the original cgroup mount root. */
    int rootfd = open(view_mount, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (rootfd < 0)
        fail("open namespace-rooted cgroup mount");
    const struct raw_open_how how = {
        .flags = O_PATH | O_DIRECTORY | O_CLOEXEC,
        .resolve = RESOLVE_IN_ROOT,
    };
    int parentfd = syscall(SYS_openat2, rootfd, "child/../..", &how, sizeof(how));
    if (parentfd < 0) {
        int saved = errno;
        cleanup_fd(&rootfd, "close namespace-rooted cgroup mount descriptor");
        errno = saved;
        fail("resolve dotdot within the cgroup lookup root");
    }
    int stat_ok = fstat(rootfd, &root) == 0 && fstat(parentfd, &parent) == 0;
    cleanup_fd(&parentfd, "close confined dotdot descriptor");
    cleanup_fd(&rootfd, "close namespace-rooted cgroup mount descriptor");
    require_true(stat_ok && root.st_dev == parent.st_dev && root.st_ino == parent.st_ino,
                 "dotdot at the cgroup lookup root cannot escape");
    expect_filesystem_root_dotdot();
}

static void test_setns_preserves_membership(int parent_nsfd)
{
    move_pid(GROUP("/parent/child/cgroup.procs"), getpid());
    expect_proc_path("0::/child\n");

    int procfd = open("/proc/self/cgroup", O_RDONLY);
    if (procfd < 0) {
        fail("open /proc/self/cgroup");
    }

    if (unshare(CLONE_NEWCGROUP) != 0) {
        fail("unshare child-root cgroup namespace");
    }
    expect_proc_path("0::/\n");

    if (setns(parent_nsfd, CLONE_NEWCGROUP) != 0) {
        fail("setns parent cgroup namespace");
    }
    expect_proc_path("0::/child\n");
    expect_pid_membership(GROUP("/parent/child/cgroup.procs"), getpid(), 1);

    char content[PATH_MAX];
    if (read_text_fd(procfd, content, sizeof(content)) < 0) {
        close(procfd);
        fail("read opened /proc/self/cgroup");
    }
    close(procfd);
    require_true(strcmp(content, "0::/child\n") == 0,
                 "proc cgroup read uses namespace active at read time");
}

static void test_namespace_and_mount_lifetime(int restore_nsfd)
{
    if (pipe(lifetime_ready_pipe) != 0 || pipe(lifetime_exit_pipe) != 0)
        fail("create lifetime synchronization pipes");

    create_dir(lifetime_mount, &lifetime_dir);
    pid_t pid = fork();
    if (pid < 0) {
        fail("fork lifetime");
    }
    if (pid == 0) {
        close(lifetime_ready_pipe[0]);
        close(lifetime_exit_pipe[1]);
        /* Place the child in the sibling lifetime group from the original
         * namespace. This setup does not test delegation. */
        if (setns(root_nsfd, CLONE_NEWCGROUP) != 0)
            fail("enter original cgroup namespace for lifetime setup");
        move_pid(GROUP("/lifetime/cgroup.procs"), getpid());
        if (unshare(CLONE_NEWCGROUP) != 0) {
            fail("unshare lifetime cgroup namespace");
        }
        int own_nsfd = open("/proc/self/ns/cgroup", O_RDONLY | O_CLOEXEC);
        if (own_nsfd < 0) {
            fail("open own cgroup namespace");
        }
        int fsfd = syscall(SYS_fsopen, "cgroup2", FSOPEN_CLOEXEC);
        if (fsfd < 0) {
            fail("fsopen cgroup2");
        }
        if (setns(restore_nsfd, CLONE_NEWCGROUP) != 0) {
            fail("switch namespace before cgroup2 CREATE");
        }
        if (syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) != 0) {
            fail("fsconfig CREATE cgroup2");
        }
        int mfd = syscall(SYS_fsmount, fsfd, FSMOUNT_CLOEXEC, 0);
        if (mfd < 0) {
            fail("fsmount cgroup2");
        }
        close(fsfd);
        if (syscall(SYS_move_mount, mfd, "", AT_FDCWD, lifetime_mount,
                    MOVE_MOUNT_F_EMPTY_PATH) != 0) {
            fail("move_mount cgroup2");
        }
        close(mfd);
        if (setns(own_nsfd, CLONE_NEWCGROUP) != 0) {
            fail("restore lifetime cgroup namespace");
        }
        close(own_nsfd);
        expect_proc_path("0::/\n");
        if (write(lifetime_ready_pipe[1], "R", 1) != 1) {
            fail("signal lifetime ready");
        }
        close(lifetime_ready_pipe[1]);
        char release;
        if (read(lifetime_exit_pipe[0], &release, 1) != 1 || release != 'X') {
            fail("wait lifetime release");
        }
        close(lifetime_exit_pipe[0]);
        _exit(0);
    }

    active_child = pid;
    cleanup_fd(&lifetime_ready_pipe[1], "close parent's copy of lifetime readiness writer");
    cleanup_fd(&lifetime_exit_pipe[0], "close parent's copy of lifetime release reader");
    char ready;
    if (read(lifetime_ready_pipe[0], &ready, 1) != 1 || ready != 'R') {
        fail("read lifetime ready");
    }
    cleanup_fd(&lifetime_ready_pipe[0], "close lifetime readiness reader");
    expect_pid_membership(LIFETIME("/cgroup.procs"), pid, 1);

    char namespace_path[64];
    if (snprintf(namespace_path, sizeof(namespace_path),
                 "/proc/%d/ns/cgroup", pid) >= (int)sizeof(namespace_path)) {
        fail_message("namespace path overflow");
    }
    lifetime_nsfd = open(namespace_path, O_RDONLY);
    if (lifetime_nsfd < 0) {
        fail("open child cgroup namespace");
    }

    if (write(lifetime_exit_pipe[1], "X", 1) != 1) {
        fail("release lifetime child");
    }
    cleanup_fd(&lifetime_exit_pipe[1], "close lifetime release writer");
    wait_child_ok(pid);

    expect_pid_membership(LIFETIME("/cgroup.procs"), pid, 0);
    if (setns(lifetime_nsfd, CLONE_NEWCGROUP) != 0) {
        fail("setns exited child cgroup namespace");
    }
    expect_proc_path("0::/../parent/child\n");
    if (setns(restore_nsfd, CLONE_NEWCGROUP) != 0) {
        fail("restore parent cgroup namespace");
    }

    errno = 0;
    require_true(rmdir(GROUP("/lifetime")) == -1 && errno == EBUSY,
                 "namespace fd and mount pin cgroup root");
    cleanup_fd(&lifetime_nsfd, "close lifetime namespace descriptor");
    errno = 0;
    require_true(rmdir(GROUP("/lifetime")) == -1 && errno == EBUSY,
                 "live mount keeps cgroup root pinned");
    if (umount2(lifetime_mount, 0) != 0) {
        fail("unmount lifetime cgroup2");
    }
    if (rmdir(GROUP("/lifetime")) != 0) {
        fail("remove released lifetime cgroup");
    }
    created_lifetime = 0;
    printf("PASS: final close and unmount release cgroup root\n");
    require_true(rmdir(lifetime_mount) == 0, "remove private lifetime mountpoint");
    lifetime_dir = 0;
}

int main(void)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    char init_group[PATH_MAX];
    require_true(read_text_file("/proc/1/cgroup", init_group, sizeof(init_group)) > 0,
                 "namespace init has a readable cgroup entry");

    require_true(test_workspace_path(global_mount, sizeof(global_mount), "global") == 0 &&
                 test_workspace_path(view_mount, sizeof(view_mount), "view") == 0 &&
                 test_workspace_path(lifetime_mount, sizeof(lifetime_mount), "lifetime") == 0,
                 "resolve private cgroup mountpoints");
    const char *name = strrchr(getenv("STARRY_TEST_TMPDIR"), '/') + 1;
    snprintf(owned_group, sizeof(owned_group), "%s/%s", global_mount, name);
    ssize_t len = read_text_file("/proc/self/cgroup", original_membership,
                                 sizeof(original_membership));
    require_true(len > 4 && len < (ssize_t)sizeof(original_membership) - 1 &&
                 strncmp(original_membership, "0::/", 4) == 0 &&
                 strchr(original_membership, '\n') == original_membership + len - 1,
                 "save original cgroup membership");
    snprintf(original_procs, sizeof(original_procs), "%s%.*s/cgroup.procs",
             global_mount, len == 5 ? 0 : (int)len - 4, original_membership + 3);

    owner = getpid();
    require_true(atexit(cleanup) == 0, "register parent cleanup for assertion failures");
    if (signal(SIGPIPE, SIG_IGN) == SIG_ERR)
        fail("ignore SIGPIPE so child failure can be reported and cleaned up");
    root_nsfd = open("/proc/self/ns/cgroup", O_RDONLY | O_CLOEXEC);
    if (root_nsfd < 0)
        fail("save original cgroup namespace");
    create_dir(global_mount, &global_dir);
    if (mount("none", global_mount, "cgroup2", 0, NULL) != 0)
        fail("mount global cgroup view with the boot default options");
    global_mounted = 1;
    /* A runner hard timeout cannot execute this case's cleanup. */
    create_dir(owned_group, &owned);
    create_dir(GROUP("/parent"), &created_parent);
    create_dir(GROUP("/parent/child"), &created_child);
    create_dir(GROUP("/sibling"), &created_sibling);
    create_dir(GROUP("/lifetime"), &created_lifetime);

    pid_t self = getpid();
    moved = 1;
    move_pid(GROUP("/parent/cgroup.procs"), self);
    expect_pid_membership(GROUP("/parent/cgroup.procs"), self, 1);
    expect_pid_membership(original_procs, self, 0);

    unsigned long long root_namespace_id =
        get_ns_id("/proc/self/ns/cgroup");
    if (unshare(CLONE_NEWCGROUP) != 0) {
        fail("unshare(CLONE_NEWCGROUP)");
    }
    switched_namespace = 1;
    unsigned long long parent_namespace_id =
        get_ns_id("/proc/self/ns/cgroup");
    require_true(parent_namespace_id != root_namespace_id,
                 "unshare creates a distinct cgroup namespace");
    expect_proc_path("0::/\n");

    parent_nsfd = open("/proc/self/ns/cgroup", O_RDONLY);
    if (parent_nsfd < 0) {
        fail("open parent cgroup namespace");
    }

    test_fork_and_clone(parent_namespace_id);
    test_descendant_view();
    test_mount_view();
    test_setns_preserves_membership(parent_nsfd);
    test_namespace_and_mount_lifetime(parent_nsfd);

    cleanup();
    if (__fail != 0)
        return 1;
    printf("TEST_CGROUP_NS_PASSED\n");
    return 0;
}
