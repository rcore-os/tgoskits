#define _GNU_SOURCE
#include "test_framework.h"
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <stdint.h>
#include <sched.h>
#include <signal.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_fchmodat2
#define SYS_fchmodat2 452
#endif

#ifndef SYS_openat2
#define SYS_openat2 437
#endif

/* Linux openat2 ABI; the minimal guest sysroot has no linux/openat2.h. */
struct raw_open_how {
    uint64_t flags;
    uint64_t mode;
    uint64_t resolve;
};

static int expect_raw_cwd(const char *expected)
{
    char buf[PATH_MAX] = {0};
    long length = (long)strlen(expected) + 1;
    long ret = syscall(SYS_getcwd, buf, sizeof(buf));
    if (ret != length || strcmp(buf, expected) != 0) {
        fprintf(stderr, "FAIL: raw getcwd returned %ld '%s', expected %ld '%s'\n",
                ret, buf, length, expected);
        return 1;
    }
    errno = 0;
    if (syscall(SYS_getcwd, NULL, length - 1) != -1 || errno != ERANGE) {
        fprintf(stderr, "FAIL: raw getcwd must check size before pointer, errno=%d\n", errno);
        return 1;
    }
    errno = 0;
    if (syscall(SYS_getcwd, NULL, length) != -1 || errno != EFAULT) {
        fprintf(stderr, "FAIL: raw getcwd with sufficient size and NULL, errno=%d\n", errno);
        return 1;
    }
    return 0;
}

static int expect_same_directory(int expected, int actual, const char *operation)
{
    struct stat a, b;
    if (actual < 0 || fstat(expected, &a) != 0 || fstat(actual, &b) != 0) {
        fprintf(stderr, "FAIL: %s: %s\n", operation, strerror(errno));
        return 1;
    }
    if (a.st_dev != b.st_dev || a.st_ino != b.st_ino) {
        fprintf(stderr, "FAIL: %s escaped the covered process root\n", operation);
        return 1;
    }
    return 0;
}

static int check_covered_root_boundary(const char *outside_marker)
{
    int dot = (int)syscall(SYS_openat, AT_FDCWD, ".", O_PATH | O_DIRECTORY, 0);
    int parent = (int)syscall(SYS_openat, AT_FDCWD, "..", O_PATH | O_DIRECTORY, 0);
    int failed = expect_same_directory(dot, parent, "openat(..)");
    if (parent >= 0) {
        errno = 0;
        int marker = (int)syscall(SYS_openat, parent, outside_marker, O_RDONLY, 0);
        if (marker >= 0 || errno != ENOENT) {
            fprintf(stderr, "FAIL: root-external marker reachable, fd=%d errno=%d\n",
                    marker, errno);
            failed = 1;
        }
        if (marker >= 0) close(marker);
        close(parent);
    }
    struct raw_open_how how = {.flags = O_PATH | O_DIRECTORY};
    parent = (int)syscall(SYS_openat2, AT_FDCWD, "../..", &how, sizeof(how));
    failed |= expect_same_directory(dot, parent, "openat2(../..)");
    if (parent >= 0) close(parent);
#ifdef SYS_open
    parent = (int)syscall(SYS_open, "..", O_PATH | O_DIRECTORY, 0);
    failed |= expect_same_directory(dot, parent, "open(..)");
    if (parent >= 0) close(parent);
#endif
    /* A dirfd is a permission starting point, not a containment root. */
    if (mkdir("child", 0700) != 0) {
        perror("FAIL: create child directory");
        if (dot >= 0) close(dot);
        return 1;
    }
    int child = (int)syscall(SYS_openat, AT_FDCWD, "child", O_PATH | O_DIRECTORY, 0);
    parent = (int)syscall(SYS_openat, child, "..", O_PATH | O_DIRECTORY, 0);
    failed |= expect_same_directory(dot, parent, "openat(child, ..)");
    if (parent >= 0) close(parent);
    if (child >= 0) close(child);
    if (syscall(SYS_chdir, "../..") != 0) {
        perror("FAIL: chdir(../..)");
        failed = 1;
    }
    parent = (int)syscall(SYS_openat, AT_FDCWD, ".", O_PATH | O_DIRECTORY, 0);
    failed |= expect_same_directory(dot, parent, "chdir(../..)");
    if (parent >= 0) close(parent);
    if (dot >= 0) close(dot);
    if (!failed) printf("INFO: covered process root contains dotdot traversal\n");
    return failed;
}

static int check_covered_root_cwd(const char *root, int outside, const char *outside_marker, int layers)
{
    /* The saved process root is the covered location, not the new mount root.
     * Resolve relative to the outside cwd so lookup enters the new mount. */
    const char *relative_root = root + 1;
    struct stat original;
    if (stat(relative_root, &original) != 0) {
        perror("FAIL: capture uncovered process root");
        return 1;
    }
    int mounted = 0;
    int failed = 0, restored;
    for (; mounted < layers; ++mounted) {
        if (mount("tmpfs", relative_root, "tmpfs", 0, NULL) != 0) {
            perror("FAIL: mount over process root");
            failed = 1;
            goto cleanup;
        }
    }
    if (chdir(relative_root) != 0) {
        perror("FAIL: enter covering mount");
        failed = 1;
    } else if (expect_raw_cwd("/") != 0) {
        failed = 1;
    } else if (mkdir("nested", 0700) != 0 || chdir("nested") != 0) {
        perror("FAIL: enter covering mount descendant");
        failed = 1;
    } else {
        failed = expect_raw_cwd("/nested");
    }
    if (!failed && chdir("..") == 0) {
        /* The child has no preparation fd outside its root. The parent keeps
         * its own fd only to detach the mount after the child exits. */
        fflush(NULL);
        pid_t child = fork();
        if (child == 0) {
            if (close(outside) != 0) exit(1);
            exit(check_covered_root_boundary(outside_marker));
        }
        int status = 0;
        pid_t waited = -1;
        if (child > 0) {
            do {
                waited = waitpid(child, &status, 0);
            } while (waited < 0 && errno == EINTR);
        }
        failed = child < 0 || waited != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
    } else {
        failed = 1;
    }
cleanup:
    restored = fchdir(outside) == 0;
    CHECK_CLEANUP(restored, "restore outside cwd before detaching covering mounts");
    if (!restored)
        return 1; /* Relative lookup would target the wrong mount. */
    for (; mounted > 0; --mounted) {
        int detached = umount(relative_root) == 0;
        CHECK_CLEANUP(detached, "detach owned covering tmpfs layer");
        if (!detached)
            return 1; /* Do not treat another attempt at the same layer as progress. */
    }
    struct stat uncovered;
    errno = 0;
    CHECK_CLEANUP(stat(relative_root, &uncovered) == 0 &&
                  uncovered.st_dev == original.st_dev && uncovered.st_ino == original.st_ino,
                  "read back the uncovered process root");
    return failed || __cleanup_failure != 0;
}

static int check_chroot_cwd(const char *root, const char *outside_marker)
{
    int failed = 1;
    int outside = open("/", O_RDONLY | O_DIRECTORY);
    if (outside < 0 || syscall(SYS_chroot, root) != 0 || chdir("/") != 0) {
        perror("FAIL: prepare chroot cwd");
        goto cleanup;
    }
    if (expect_raw_cwd("/") != 0) goto cleanup;
    if (chdir("/nested") != 0) {
        perror("FAIL: chdir nested");
        goto cleanup;
    }
    if (expect_raw_cwd("/nested") != 0) goto cleanup;
    /* An open directory can remain outside the new process root. Test the raw
     * syscall because libc may reject Linux's non-absolute unreachable path. */
    if (fchdir(outside) != 0) {
        perror("FAIL: restore outside cwd");
        goto cleanup;
    }
    if (expect_raw_cwd("(unreachable)/") != 0) goto cleanup;
    failed = check_covered_root_cwd(root, outside, outside_marker, 1);
    if (!failed) failed = check_covered_root_cwd(root, outside, outside_marker, 2);
cleanup:
    if (outside >= 0)
        CHECK_CLEANUP(close(outside) == 0, "close saved outside directory");
    if (!failed) printf("INFO: raw getcwd respects the process root and unreachable cwd\n");
    return failed;
}

static int test_chroot_cwd(void)
{
    /* Parent owns the workspace paths; the child restores cwd and unmounts each
     * covering layer before the parent reaps it and removes the fixtures. */
    char root[PATH_MAX], marker[PATH_MAX];
    if (test_workspace_path(root, sizeof(root), "root-cwd-XXXXXX") != 0 ||
        test_workspace_path(marker, sizeof(marker), "root-outside-XXXXXX") != 0 ||
        mkdtemp(root) == NULL) {
        perror("FAIL: mkdtemp");
        return 1;
    }
    char nested[sizeof(root) + sizeof("/nested")];
    snprintf(nested, sizeof(nested), "%s/nested", root);
    if (mkdir(nested, 0700) != 0) {
        perror("FAIL: mkdir nested");
        CHECK_CLEANUP(rmdir(root) == 0, "remove chroot directory");
        return 1;
    }
    int failed = 0;
    int marker_fd = mkstemp(marker);
    if (marker_fd < 0) {
        perror("FAIL: create outside marker");
        failed = 1;
        goto cleanup_directories;
    }
    int closed = close(marker_fd) == 0;
    CHECK_CLEANUP(closed, "close outside marker");
    if (!closed) {
        failed = 1;
        goto cleanup_marker;
    }
    fflush(NULL);
    pid_t child = fork();
    if (child == 0) {
        int result = check_chroot_cwd(root, strrchr(marker, '/') + 1);
        exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : result);
    }
    int status = 0;
    pid_t waited = -1;
    if (child > 0) {
        do {
            waited = waitpid(child, &status, 0);
        } while (waited < 0 && errno == EINTR);
    }
    failed = child < 0 || waited != child;
    if (failed) perror("FAIL: chroot child");
    if (child > 0) {
        CHECK_CLEANUP(waited == child, "reap owned chroot child");
        errno = 0;
        CHECK_CLEANUP(waited != child || !WIFEXITED(status) ||
                      WEXITSTATUS(status) != STARRY_TEST_STATUS_CLEANUP_FAILED,
                      "verify chroot child cleanup");
    }
    failed = failed || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
cleanup_marker:
    CHECK_CLEANUP(unlink(marker) == 0, "clean outside marker");
cleanup_directories:
    CHECK_CLEANUP(rmdir(nested) == 0, "clean nested directory");
    CHECK_CLEANUP(rmdir(root) == 0, "clean chroot directory");
    return failed;
}

static int readlink_to(const char *path, char *buf, size_t bufsize)
{
    ssize_t n = readlink(path, buf, bufsize - 1);
    if (n < 0) {
        fprintf(stderr, "FAIL: readlink(%s): %s\n", path, strerror(errno));
        return -1;
    }
    buf[n] = '\0';
    return 0;
}

static int assert_symlink(const char *path)
{
    struct stat st;
    if (lstat(path, &st) != 0) {
        fprintf(stderr, "FAIL: lstat(%s): %s\n", path, strerror(errno));
        return -1;
    }
    if (!S_ISLNK(st.st_mode)) {
        fprintf(stderr, "FAIL: %s is not a symlink (mode=0%o)\n", path, st.st_mode);
        return -1;
    }
    return 0;
}


#define MAGIC_CHECK(expr) do { \
    if (!(expr)) { \
        fprintf(stderr, "FAIL: %s, line %d, errno=%d (%s)\n", #expr, __LINE__, errno, strerror(errno)); \
        return 1; \
    } \
} while (0)

/* Keep these UAPI values here for guest sysroots without linux/openat2.h. */
enum {
    WALK_NO_XDEV = 0x01, WALK_NO_MAGICLINKS = 0x02, WALK_NO_SYMLINKS = 0x04,
    WALK_BENEATH = 0x08, WALK_IN_ROOT = 0x10, WALK_CACHED = 0x20
};

static void *check_thread_proc(void *opaque)
{
    int *ok = opaque;
    char thread[128], path[128], wanted[64];
    long tid = syscall(SYS_gettid);
    snprintf(wanted, sizeof(wanted), "%d/task/%ld", getpid(), tid);
    snprintf(path, sizeof(path), "/proc/%ld/status", tid);
    int fd = (int)syscall(SYS_openat, AT_FDCWD, path, O_RDONLY, 0);
    snprintf(path, sizeof(path), "/proc/%s/task", wanted);
    struct stat st;
    errno = 0;
    *ok = fd >= 0 && stat(path, &st) == -1 && errno == ENOENT
        && readlink_to("/proc/thread-self", thread, sizeof(thread)) == 0
        && !strcmp(thread, wanted);
    if (fd >= 0) close(fd);
    return NULL;
}

static int check_proc_directory_owners(void)
{
    char pid[64], task[80], tid[96];
    snprintf(pid, sizeof(pid), "/proc/%d", getpid());
    snprintf(task, sizeof(task), "%s/task", pid);
    snprintf(tid, sizeof(tid), "%s/%ld", task, syscall(SYS_gettid));
    const char *paths[] = {pid, task, tid};
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); i++) {
        struct stat st;
        MAGIC_CHECK(stat(paths[i], &st) == 0);
        MAGIC_CHECK(S_ISDIR(st.st_mode) && (st.st_mode & 0777) == 0555);
        MAGIC_CHECK(st.st_uid == geteuid() && st.st_gid == getegid());
    }
    return 0;
}

static int check_proc_links_and_permissions(void)
{
    char target[128], expected[32], bad_pid[64];
    struct stat st;
    MAGIC_CHECK(readlink_to("/proc/self", target, sizeof(target)) == 0);
    snprintf(expected, sizeof(expected), "%d", getpid());
    MAGIC_CHECK(strcmp(target, expected) == 0);
    MAGIC_CHECK(readlink_to("/proc/mounts", target, sizeof(target)) == 0);
    MAGIC_CHECK(strcmp(target, "self/mounts") == 0);
    snprintf(bad_pid, sizeof(bad_pid), "/proc/0%d", getpid());
    MAGIC_CHECK(stat(bad_pid, &st) == -1 && errno == ENOENT);
    MAGIC_CHECK(stat("/proc/cmdline", &st) == 0 && (st.st_mode & 0777) == 0444 && st.st_size == 0);

    pthread_t thread;
    int thread_ok = 0;
    MAGIC_CHECK(pthread_create(&thread, NULL, check_thread_proc, &thread_ok) == 0);
    MAGIC_CHECK(pthread_join(thread, NULL) == 0 && thread_ok);

    pid_t child = fork();
    MAGIC_CHECK(child >= 0);
    if (child == 0) {
        if (setgid(65534) || setuid(65534)) _exit(1);
        errno = 0;
        if (syscall(SYS_openat, AT_FDCWD, "/proc/cmdline", O_WRONLY, 0) != -1 || errno != EACCES)
            _exit(2);
        int dir = (int)syscall(SYS_openat, AT_FDCWD, "/proc/self/fd", O_RDONLY | O_DIRECTORY, 0);
        if (dir < 0) _exit(3);
        char path[64];
        snprintf(path, sizeof(path), "/proc/%d/cwd", getppid());
        if (syscall(SYS_openat, AT_FDCWD, path, O_PATH, 0) != -1 || errno != EACCES)
            _exit(4);
        _exit(check_proc_directory_owners());
    }
    int status;
    MAGIC_CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    return 0;
}

#define FIXTURE_CHECK(expr) do { \
    if (!(expr)) { \
        fprintf(stderr, "FAIL: %s:%d: %s (errno=%d)\n", __func__, __LINE__, #expr, errno); \
        goto cleanup; \
    } \
} while (0)

static void fixture_release(int result, const char *operation, int *failed)
{
    CHECK_CLEANUP(result == 0, operation);
    if (result != 0) {
        *failed = 1;
    }
}

static int close_owned(int *fd)
{
    int value = *fd;
    *fd = -1;
    return value < 0 ? 0 : close(value);
}

static int check_magic_target_identity(void)
{
    char tmp[PATH_MAX];
    int failed = 1, created = 0, old_dir = 0, new_dir = 0, changed_cwd = 0;
    const char *payload = NULL;
    int relative_link = 0, cwd = -1, base = -1, held = -1, contents = -1, reopened = -1;
    int procfd = -1, deleted = -1, linkfd = -1, ns_link = -1, ns_path = -1, ns = -1;
    int scoped = -1, mode_fd = -1, tree = -1, tree_link = -1, restricted_link = -1, reopened_ns = -1;

    FIXTURE_CHECK(test_workspace_path(tmp, sizeof(tmp), "proc-magic-XXXXXX") == 0);
    FIXTURE_CHECK((created = mkdtemp(tmp) != NULL));
    base = open(tmp, O_RDONLY | O_DIRECTORY);
    FIXTURE_CHECK(base >= 0 && (old_dir = mkdirat(base, "old", 0700) == 0));
    held = openat(base, "old", O_RDONLY | O_DIRECTORY);
    FIXTURE_CHECK(held >= 0);
    contents = openat(held, "probe", O_RDWR | O_CREAT | O_EXCL, 0600);
    FIXTURE_CHECK(contents >= 0);
    payload = "probe";
    FIXTURE_CHECK(write(contents, "live", 4) == 4);
    FIXTURE_CHECK(renameat(base, "old", base, "new") == 0);
    old_dir = 0;
    new_dir = 1;
    /* A lookup that repeats the path string must not accidentally succeed. */
    FIXTURE_CHECK((old_dir = mkdirat(base, "old", 0700) == 0));
    char fdlink[128], nested[160], text[PATH_MAX];
    snprintf(fdlink, sizeof(fdlink), "/proc/self/fd/%d", held);
    snprintf(nested, sizeof(nested), "%s/probe", fdlink);
    reopened = (int)syscall(SYS_openat, AT_FDCWD, nested, O_RDONLY, 0);
    FIXTURE_CHECK(reopened >= 0);
    char data[8] = {0};
    FIXTURE_CHECK(read(reopened, data, 4) == 4 && !memcmp(data, "live", 4));
    struct stat st, expected;
    FIXTURE_CHECK(fstat(contents, &expected) == 0 && fstatat(AT_FDCWD, nested, &st, 0) == 0);
    FIXTURE_CHECK(st.st_ino == expected.st_ino && st.st_dev == expected.st_dev);
#ifdef SYS_statx
    /* The minimal sysroot does not ship the statx UAPI header. */
    struct { uint64_t prefix[4]; uint64_t inode; uint64_t rest[27]; } stx;
    FIXTURE_CHECK(syscall(SYS_statx, AT_FDCWD, nested, 0, 0x100 /* STATX_INO */, &stx) == 0);
    FIXTURE_CHECK(stx.inode == expected.st_ino);
#endif
    FIXTURE_CHECK(readlink_to(fdlink, text, sizeof(text)) == 0 && strstr(text, "/new") != NULL);
    FIXTURE_CHECK((relative_link = symlinkat("probe", held, "relative") == 0));
    snprintf(nested, sizeof(nested), "%s/relative", fdlink);
    FIXTURE_CHECK(readlink_to(nested, text, sizeof(text)) == 0 && !strcmp(text, "probe"));
    cwd = open(".", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    FIXTURE_CHECK(cwd >= 0);
    FIXTURE_CHECK((changed_cwd = syscall(SYS_chdir, fdlink) == 0));
    FIXTURE_CHECK(syscall(SYS_chdir, "/proc/self/cwd") == 0);
    char newpath[sizeof(tmp) + sizeof("/new")];
    snprintf(newpath, sizeof(newpath), "%s/new", tmp);
    FIXTURE_CHECK(expect_raw_cwd(newpath) == 0);
    FIXTURE_CHECK(fchdir(cwd) == 0);
    changed_cwd = 0;
    FIXTURE_CHECK(close_owned(&cwd) == 0);
#ifdef SYS_open_tree
    tree = (int)syscall(SYS_open_tree, AT_FDCWD, fdlink, 0);
    FIXTURE_CHECK(expect_same_directory(held, tree, "open_tree(procfd)") == 0);
    FIXTURE_CHECK(close_owned(&tree) == 0);
#endif
    procfd = open("/proc/self/fd", O_RDONLY | O_DIRECTORY);
    FIXTURE_CHECK(procfd >= 0);
    char relative[48];
    snprintf(relative, sizeof(relative), "%d/probe", held);
    const struct { uint64_t flags; int error; } reject[] = {
        { WALK_NO_MAGICLINKS, ELOOP }, { WALK_NO_SYMLINKS, ELOOP },
        { WALK_NO_XDEV, EXDEV }, { WALK_BENEATH, EXDEV }, { WALK_IN_ROOT, EXDEV },
        { WALK_IN_ROOT | WALK_BENEATH, EINVAL }, { WALK_CACHED, EAGAIN },
    };
    for (size_t i = 0; i < sizeof(reject) / sizeof(reject[0]); ++i) {
        struct raw_open_how how = {.flags = O_RDONLY, .resolve = reject[i].flags};
        long fd = syscall(SYS_openat2, procfd, relative, &how, sizeof(how));
        if (fd != -1 || errno != reject[i].error) {
            fprintf(stderr, "FAIL: openat2 resolve=%#llx fd=%ld errno=%d expected=%d\n",
                    (unsigned long long)how.resolve, fd, errno, reject[i].error);
            if (fd >= 0) fixture_release(close((int)fd), "close unexpected traversal fd", &failed);
            goto cleanup;
        }
    }
    struct raw_open_how how = {.flags = O_RDONLY, .resolve = WALK_IN_ROOT | WALK_NO_MAGICLINKS};
    scoped = (int)syscall(SYS_openat2, held, "/../probe", &how, sizeof(how));
    FIXTURE_CHECK(scoped >= 0);
    FIXTURE_CHECK(close_owned(&scoped) == 0);

    const int access[] = { O_RDONLY, O_WRONLY, O_RDWR, O_PATH };
    const mode_t permissions[] = { 0500, 0300, 0700, 0000 };
    for (size_t i = 0; i < sizeof(access) / sizeof(access[0]); ++i) {
        mode_fd = openat(held, "probe", access[i]);
        FIXTURE_CHECK(mode_fd >= 0);
        snprintf(nested, sizeof(nested), "%d", mode_fd);
        FIXTURE_CHECK(fstatat(procfd, nested, &st, AT_SYMLINK_NOFOLLOW) == 0);
        FIXTURE_CHECK(S_ISLNK(st.st_mode) && (st.st_mode & 0777) == permissions[i] && st.st_size == 64);
        if (access[i] == O_PATH) {
            FIXTURE_CHECK(syscall(SYS_fchmod, mode_fd, 0600) == -1 && errno == EBADF);
            FIXTURE_CHECK(syscall(SYS_fchmodat2, mode_fd, "", 0600, AT_EMPTY_PATH) == 0);
            FIXTURE_CHECK(fstat(mode_fd, &st) == 0 && (st.st_mode & 0777) == 0600);
            FIXTURE_CHECK(syscall(SYS_fchmodat2, procfd, nested, 0640, 0) == 0);
            FIXTURE_CHECK(syscall(SYS_fchmodat2, mode_fd, NULL, 0660, AT_EMPTY_PATH) == -1 && errno == EFAULT);
            FIXTURE_CHECK(fstat(mode_fd, &st) == 0 && (st.st_mode & 0777) == 0640);
        }
        FIXTURE_CHECK(close_owned(&mode_fd) == 0);
    }

    snprintf(fdlink, sizeof(fdlink), "/proc/self/fd/%d", contents);
    FIXTURE_CHECK(renameat(held, "probe", held, "removed") == 0);
    payload = "removed";
    FIXTURE_CHECK(unlinkat(held, "removed", 0) == 0);
    payload = NULL;
    FIXTURE_CHECK(readlink_to(fdlink, text, sizeof(text)) == 0 && strstr(text, " (deleted)") != NULL);
    deleted = (int)syscall(SYS_openat, AT_FDCWD, fdlink, O_RDONLY, 0);
    FIXTURE_CHECK(deleted >= 0 && read(deleted, data, 4) == 4 && !memcmp(data, "live", 4));
    FIXTURE_CHECK(syscall(SYS_openat, AT_FDCWD, fdlink, O_RDONLY | O_NOFOLLOW, 0) == -1 && errno == ELOOP);
    linkfd = (int)syscall(SYS_openat, AT_FDCWD, fdlink, O_PATH | O_NOFOLLOW, 0);
    FIXTURE_CHECK(linkfd >= 0 && fstat(linkfd, &st) == 0 && S_ISLNK(st.st_mode));
#ifdef SYS_open_tree
    tree_link = (int)syscall(SYS_open_tree, AT_FDCWD, fdlink, AT_SYMLINK_NOFOLLOW);
    FIXTURE_CHECK(tree_link >= 0 && fstat(tree_link, &st) == 0 && S_ISLNK(st.st_mode));
    FIXTURE_CHECK(close_owned(&tree_link) == 0);
#endif
    how.flags = O_PATH | O_NOFOLLOW;
    how.resolve = WALK_NO_MAGICLINKS | WALK_NO_SYMLINKS;
    restricted_link = (int)syscall(SYS_openat2, procfd, strrchr(fdlink, '/') + 1, &how, sizeof(how));
    FIXTURE_CHECK(restricted_link >= 0 && fstat(restricted_link, &st) == 0 && S_ISLNK(st.st_mode));
    FIXTURE_CHECK(close_owned(&restricted_link) == 0);
    /* musl substitutes a one-byte buffer for zero-length readlinkat. */
    FIXTURE_CHECK(syscall(SYS_readlinkat, linkfd, "", text, 0) == -1 && errno == EINVAL);
    FIXTURE_CHECK(syscall(SYS_readlinkat, -1, NULL, NULL, 0) == -1 && errno == EINVAL);
    FIXTURE_CHECK(syscall(SYS_readlinkat, -1, NULL, text, sizeof(text)) == -1 && errno == EFAULT);
    FIXTURE_CHECK(syscall(SYS_readlinkat, -1, "", text, sizeof(text)) == -1 && errno == EBADF);
    FIXTURE_CHECK(syscall(SYS_readlinkat, linkfd, "child", text, sizeof(text)) == -1 && errno == ENOTDIR);
    FIXTURE_CHECK(syscall(SYS_readlinkat, held, "", text, sizeof(text)) == -1 && errno == ENOENT);
    FIXTURE_CHECK(syscall(SYS_readlinkat, AT_FDCWD, "", text, sizeof(text)) == -1 && errno == ENOENT);
    FIXTURE_CHECK(syscall(SYS_readlinkat, -1, "relative", NULL, sizeof(text)) == -1 && errno == EBADF);
    FIXTURE_CHECK(syscall(SYS_readlinkat, -1, fdlink, NULL, sizeof(text)) == -1 && errno == EFAULT);
    FIXTURE_CHECK(syscall(SYS_readlinkat, linkfd, "", NULL, sizeof(text)) == -1 && errno == EFAULT);
    FIXTURE_CHECK(syscall(SYS_readlinkat, deleted, "", NULL, sizeof(text)) == -1 && errno == ENOENT);
    FIXTURE_CHECK(syscall(SYS_readlinkat, held, "removed", NULL, sizeof(text)) == -1 && errno == ENOENT);
    char prefix[5] = {0, 0, 0, 0, 1};
    FIXTURE_CHECK(syscall(SYS_readlinkat, linkfd, "", prefix, 4) == 4 && prefix[4] == 1);
    ssize_t linklen = syscall(SYS_readlinkat, linkfd, "", text, sizeof(text) - 1);
    FIXTURE_CHECK(linklen > 4 && !memcmp(prefix, text, 4));
#ifdef SYS_readlink
    FIXTURE_CHECK(syscall(SYS_readlink, "", text, sizeof(text)) == -1 && errno == ENOENT);
    FIXTURE_CHECK(syscall(SYS_readlink, NULL, NULL, 0) == -1 && errno == EINVAL);
    FIXTURE_CHECK(syscall(SYS_readlink, fdlink, NULL, sizeof(text)) == -1 && errno == EFAULT);
#endif
    text[linklen] = '\0';
    if (!strstr(text, "/new/removed (deleted)")) {
        fprintf(stderr, "FAIL: readlinkat after rename and unlink: %s\n", text);
        goto cleanup;
    }
    FIXTURE_CHECK(syscall(SYS_readlinkat, deleted, "", text, sizeof(text)) == -1 && errno == ENOENT);
    snprintf(nested, sizeof(nested), "%s/", fdlink);
    FIXTURE_CHECK(syscall(SYS_openat, AT_FDCWD, nested, O_PATH, 0) == -1 && errno == ENOTDIR);

    FIXTURE_CHECK(readlink_to("/proc/self/ns/mnt", text, sizeof(text)) == 0 && !strncmp(text, "mnt:[", 5));
    FIXTURE_CHECK(lstat("/proc/self/ns/mnt", &st) == 0 && S_ISLNK(st.st_mode) && (st.st_mode & 0777) == 0777);
    ns_link = (int)syscall(SYS_openat, AT_FDCWD, "/proc/self/ns/mnt", O_PATH | O_NOFOLLOW, 0);
    ns_path = (int)syscall(SYS_openat, AT_FDCWD, "/proc/self/ns/mnt", O_PATH, 0);
    ns = (int)syscall(SYS_openat, AT_FDCWD, "/proc/self/ns/mnt", O_RDONLY, 0);
    FIXTURE_CHECK(ns_link >= 0 && ns_path >= 0 && ns >= 0);
    FIXTURE_CHECK(syscall(SYS_setns, ns_link, 0) == -1 && errno == EBADF);
    FIXTURE_CHECK(syscall(SYS_setns, ns_path, 0) == -1 && errno == EBADF);
    FIXTURE_CHECK(read(ns_path, data, sizeof(data)) == -1 && errno == EBADF);
    FIXTURE_CHECK(syscall(SYS_setns, ns, 0) == 0);
    snprintf(nested, sizeof(nested), "/proc/self/fd/%d", ns_path);
    FIXTURE_CHECK(readlink_to(nested, text, sizeof(text)) == 0 && !strncmp(text, "mnt:[", 5));
    reopened_ns = (int)syscall(SYS_openat, AT_FDCWD, nested, O_RDONLY, 0);
    FIXTURE_CHECK(reopened_ns >= 0 && syscall(SYS_setns, reopened_ns, 0) == 0);
    FIXTURE_CHECK(close_owned(&reopened_ns) == 0);
    FIXTURE_CHECK(syscall(SYS_openat, AT_FDCWD, "/proc/self/ns/mnt/foo", O_PATH, 0) == -1 && errno == ENOTDIR);

    failed = 0;
cleanup:
    if (changed_cwd) fixture_release(fchdir(cwd), "restore cwd", &failed);
    fixture_release(close_owned(&cwd), "close saved cwd", &failed);
    fixture_release(close_owned(&reopened_ns), "close reopened namespace", &failed);
    fixture_release(close_owned(&ns), "close namespace", &failed);
    fixture_release(close_owned(&ns_path), "close namespace path", &failed);
    fixture_release(close_owned(&ns_link), "close namespace link", &failed);
    fixture_release(close_owned(&restricted_link), "close restricted link", &failed);
    fixture_release(close_owned(&tree_link), "close tree link", &failed);
    fixture_release(close_owned(&linkfd), "close link", &failed);
    fixture_release(close_owned(&deleted), "close deleted file", &failed);
    fixture_release(close_owned(&mode_fd), "close mode probe", &failed);
    fixture_release(close_owned(&scoped), "close scoped file", &failed);
    fixture_release(close_owned(&procfd), "close proc directory", &failed);
    fixture_release(close_owned(&tree), "close mount tree", &failed);
    fixture_release(close_owned(&reopened), "close reopened file", &failed);
    if (relative_link) fixture_release(unlinkat(held, "relative", 0), "remove relative symlink", &failed);
    fixture_release(close_owned(&contents), "close probe", &failed);
    if (payload != NULL) fixture_release(unlinkat(held, payload, 0), "remove probe", &failed);
    fixture_release(close_owned(&held), "close held directory", &failed);
    if (old_dir) fixture_release(unlinkat(base, "old", AT_REMOVEDIR), "remove old directory", &failed);
    if (new_dir) fixture_release(unlinkat(base, "new", AT_REMOVEDIR), "remove new directory", &failed);
    fixture_release(close_owned(&base), "close fixture directory", &failed);
    if (created) fixture_release(rmdir(tmp), "remove magic-link fixture", &failed);
    return failed;
}

static int check_hardlink_path_identity(void)
{
    char path[PATH_MAX];
    int failed = 1, fd = -1, named = 0, linked = 0, alias_fd = -1;
    FIXTURE_CHECK(test_workspace_path(path, sizeof(path), "proc-hardlink-XXXXXX") == 0);
    fd = mkstemp(path);
    FIXTURE_CHECK((named = fd >= 0));
    char alias[sizeof(path) + 2], fdlink[64], link[PATH_MAX];
    snprintf(alias, sizeof(alias), "%s-b", path);
    snprintf(fdlink, sizeof(fdlink), "/proc/self/fd/%d", fd);
    FIXTURE_CHECK((linked = linkat(AT_FDCWD, path, AT_FDCWD, alias, 0) == 0));
    FIXTURE_CHECK(renameat(AT_FDCWD, path, AT_FDCWD, alias) == 0);
    struct stat a, b;
    FIXTURE_CHECK(stat(path, &a) == 0 && stat(alias, &b) == 0 && a.st_ino == b.st_ino);
    FIXTURE_CHECK(readlink_to(fdlink, link, sizeof(link)) == 0 && !strcmp(link, path));
    alias_fd = open(alias, O_RDONLY);
    FIXTURE_CHECK(alias_fd >= 0);
    char alias_fdlink[64];
    snprintf(alias_fdlink, sizeof(alias_fdlink), "/proc/self/fd/%d", alias_fd);
    FIXTURE_CHECK(readlink_to(alias_fdlink, link, sizeof(link)) == 0 && !strcmp(link, alias));

    /* Names of hard links are independent even when the inode stays live. */
    FIXTURE_CHECK(unlink(path) == 0);
    named = 0;
    FIXTURE_CHECK((named = linkat(AT_FDCWD, alias, AT_FDCWD, path, 0) == 0));
    char deleted[sizeof(path) + sizeof(" (deleted)")];
    snprintf(deleted, sizeof(deleted), "%s (deleted)", path);
    FIXTURE_CHECK(readlink_to(fdlink, link, sizeof(link)) == 0 && !strcmp(link, deleted));
    FIXTURE_CHECK(readlink_to(alias_fdlink, link, sizeof(link)) == 0 && !strcmp(link, alias));
    FIXTURE_CHECK(fstat(fd, &a) == 0 && stat(path, &b) == 0 && a.st_ino == b.st_ino);
    failed = 0;
cleanup:
    fixture_release(close_owned(&alias_fd), "close hardlink alias", &failed);
    fixture_release(close_owned(&fd), "close hardlink source", &failed);
    if (linked) fixture_release(unlink(alias), "remove hardlink alias", &failed);
    if (named) fixture_release(unlink(path), "remove hardlink source", &failed);
    return failed;
}

static int check_pipe_reopen_without_partner(void)
{
    int ends[2], status;
    char devfd[64], procfd[64], pathlink[64], buf[8], byte;
    struct stat orig_st, st;
    struct pollfd pfd;

    /* 1. Blocking O_RDONLY reopen via /dev/fd/N and /proc/self/fd/N after writer closes (<(...) pattern). */
    MAGIC_CHECK(pipe2(ends, 0) == 0);
    MAGIC_CHECK(write(ends[1], "ab", 2) == 2);
    MAGIC_CHECK(close(ends[1]) == 0);
    snprintf(devfd, sizeof(devfd), "/dev/fd/%d", ends[0]);
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", ends[0]);
    fflush(NULL);
    pid_t child = fork();
    MAGIC_CHECK(child >= 0);
    if (child == 0) {
        alarm(2);
        int r = (int)syscall(SYS_openat, AT_FDCWD, devfd, O_RDONLY, 0);
        if (r < 0) _exit(11);
        size_t total = 0;
        while (total < 2) {
            ssize_t n = read(r, buf + total, 2 - total);
            if (n <= 0) _exit(12);
            total += (size_t)n;
        }
        if (memcmp(buf, "ab", 2) != 0) _exit(13);
        if (read(r, &byte, 1) != 0) _exit(14);
        int r2 = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY, 0);
        if (r2 < 0 || read(r2, &byte, 1) != 0) _exit(15);
        close(r2);
        close(r);
        _exit(0);
    }
    MAGIC_CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    MAGIC_CHECK(close(ends[0]) == 0);

    /* 2. O_RDONLY | O_NONBLOCK reopen with no writers must report POLLHUP once drained (and POLLIN | POLLHUP while buffered). */
    MAGIC_CHECK(pipe2(ends, O_NONBLOCK) == 0);
    MAGIC_CHECK(write(ends[1], "z", 1) == 1);
    MAGIC_CHECK(close(ends[1]) == 0);
    snprintf(devfd, sizeof(devfd), "/dev/fd/%d", ends[0]);
    int r_nb = (int)syscall(SYS_openat, AT_FDCWD, devfd, O_RDONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(r_nb >= 0);
    pfd.fd = r_nb;
    pfd.events = POLLIN;
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & (POLLIN | POLLHUP)) == (POLLIN | POLLHUP));
    MAGIC_CHECK(read(r_nb, &byte, 1) == 1 && byte == 'z');
    pfd.events = POLLIN;
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & POLLHUP) == POLLHUP);
    MAGIC_CHECK(read(r_nb, &byte, 1) == 0);
    MAGIC_CHECK(close(r_nb) == 0 && close(ends[0]) == 0);

    /* 3. O_WRONLY and O_WRONLY | O_NONBLOCK reopen after reader closes must succeed without ENXIO or hang. */
    MAGIC_CHECK(pipe2(ends, O_NONBLOCK) == 0);
    MAGIC_CHECK(close(ends[0]) == 0);
    void (*old_sigpipe)(int) = signal(SIGPIPE, SIG_IGN);
    MAGIC_CHECK(old_sigpipe != SIG_ERR);
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", ends[1]);
    int w_nb = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(w_nb >= 0);
    pfd.fd = w_nb;
    pfd.events = POLLOUT;
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & POLLERR) == POLLERR);
    errno = 0;
    MAGIC_CHECK(write(w_nb, "x", 1) == -1 && errno == EPIPE);
    MAGIC_CHECK(close(w_nb) == 0);
    fflush(NULL);
    child = fork();
    MAGIC_CHECK(child >= 0);
    if (child == 0) {
        alarm(2);
        int w_blk = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY, 0);
        if (w_blk < 0) _exit(21);
        errno = 0;
        if (write(w_blk, "x", 1) != -1 || errno != EPIPE) _exit(22);
        close(w_blk);
        _exit(0);
    }
    int ok = waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0;
    signal(SIGPIPE, old_sigpipe);
    MAGIC_CHECK(ok && close(ends[1]) == 0);

    /* 4. Reopen via O_PATH fd after both original pipe ends are closed. */
    MAGIC_CHECK(pipe2(ends, 0) == 0);
    MAGIC_CHECK(fstat(ends[0], &orig_st) == 0);
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", ends[0]);
    int pathfd = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_PATH, 0);
    MAGIC_CHECK(pathfd >= 0);
    MAGIC_CHECK(close(ends[0]) == 0 && close(ends[1]) == 0);
    snprintf(pathlink, sizeof(pathlink), "/proc/self/fd/%d", pathfd);
    int w_only = (int)syscall(SYS_openat, AT_FDCWD, pathlink, O_WRONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(w_only >= 0);
    int r_only = (int)syscall(SYS_openat, AT_FDCWD, pathlink, O_RDONLY, 0);
    MAGIC_CHECK(r_only >= 0 && write(w_only, "k", 1) == 1 && read(r_only, &byte, 1) == 1 && byte == 'k');
    int rw_fd = (int)syscall(SYS_openat, AT_FDCWD, pathlink, O_RDWR, 0);
    MAGIC_CHECK(rw_fd >= 0 && fstat(rw_fd, &st) == 0 && S_ISFIFO(st.st_mode) && st.st_ino == orig_st.st_ino);
    MAGIC_CHECK(close(rw_fd) == 0 && close(r_only) == 0 && close(w_only) == 0 && close(pathfd) == 0);

    /* 5. Close -> reopen partner -> close again revival cycle for both ends. */
    MAGIC_CHECK(pipe2(ends, O_NONBLOCK) == 0);
    MAGIC_CHECK(close(ends[1]) == 0);
    pfd.fd = ends[0];
    pfd.events = POLLIN;
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & POLLHUP) == POLLHUP);
    MAGIC_CHECK(read(ends[0], &byte, 1) == 0);
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", ends[0]);
    int w_revived = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(w_revived >= 0);
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 0 && pfd.revents == 0);
    errno = 0;
    MAGIC_CHECK(read(ends[0], &byte, 1) == -1 && errno == EAGAIN);
    MAGIC_CHECK(write(w_revived, "r", 1) == 1);
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & (POLLIN | POLLHUP)) == POLLIN);
    MAGIC_CHECK(read(ends[0], &byte, 1) == 1 && byte == 'r');
    MAGIC_CHECK(close(w_revived) == 0);
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & POLLHUP) == POLLHUP);
    MAGIC_CHECK(read(ends[0], &byte, 1) == 0);
    MAGIC_CHECK(close(ends[0]) == 0);

    MAGIC_CHECK(pipe2(ends, O_NONBLOCK) == 0);
    MAGIC_CHECK(close(ends[0]) == 0);
    old_sigpipe = signal(SIGPIPE, SIG_IGN);
    MAGIC_CHECK(old_sigpipe != SIG_ERR);
    pfd.fd = ends[1];
    pfd.events = POLLOUT;
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & POLLERR) == POLLERR);
    errno = 0;
    MAGIC_CHECK(write(ends[1], "x", 1) == -1 && errno == EPIPE);
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", ends[1]);
    int r_revived = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(r_revived >= 0);
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & (POLLOUT | POLLERR)) == POLLOUT);
    MAGIC_CHECK(write(ends[1], "w", 1) == 1 && read(r_revived, &byte, 1) == 1 && byte == 'w');
    MAGIC_CHECK(close(r_revived) == 0);
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & POLLERR) == POLLERR);
    errno = 0;
    MAGIC_CHECK(write(ends[1], "x", 1) == -1 && errno == EPIPE);
    signal(SIGPIPE, old_sigpipe);
    MAGIC_CHECK(close(ends[1]) == 0);

    /* 6. O_RDWR | O_NONBLOCK sole survivor after both original ends close. */
    MAGIC_CHECK(pipe2(ends, 0) == 0);
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", ends[0]);
    int rw_nb = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_RDWR | O_NONBLOCK, 0);
    MAGIC_CHECK(rw_nb >= 0);
    MAGIC_CHECK(close(ends[0]) == 0 && close(ends[1]) == 0);
    errno = 0;
    MAGIC_CHECK(read(rw_nb, &byte, 1) == -1 && errno == EAGAIN);
    pfd.fd = rw_nb;
    pfd.events = POLLIN | POLLOUT;
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && pfd.revents == POLLOUT);
    MAGIC_CHECK(write(rw_nb, "rw", 2) == 2 && read(rw_nb, buf, 2) == 2 && !memcmp(buf, "rw", 2));
    int fl = fcntl(rw_nb, F_GETFL);
    MAGIC_CHECK(fl >= 0 && (fl & O_ACCMODE) == O_RDWR && (fl & O_NONBLOCK) == O_NONBLOCK);
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", rw_nb);
    int r_after_rw = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(r_after_rw >= 0 && close(rw_nb) == 0);
    pfd.fd = r_after_rw;
    pfd.events = POLLIN;
    pfd.revents = 0;
    MAGIC_CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & POLLHUP) == POLLHUP);
    MAGIC_CHECK(read(r_after_rw, &byte, 1) == 0 && close(r_after_rw) == 0);

    /* 7. Cross-direction ends[0] -> O_WRONLY reopen; 0-byte write vs real SIGPIPE. */
    MAGIC_CHECK(pipe2(ends, O_NONBLOCK) == 0);
    MAGIC_CHECK(close(ends[1]) == 0);
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", ends[0]);
    int w_cross = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(w_cross >= 0);
    MAGIC_CHECK(write(w_cross, "c", 1) == 1 && read(ends[0], &byte, 1) == 1 && byte == 'c');
    MAGIC_CHECK(close(ends[0]) == 0);
    MAGIC_CHECK(write(w_cross, "", 0) == 0);
    fflush(NULL);
    child = fork();
    MAGIC_CHECK(child >= 0);
    if (child == 0) {
        signal(SIGPIPE, SIG_DFL);
        if (write(w_cross, "", 0) != 0) _exit(31);
        (void)write(w_cross, "z", 1);
        _exit(32);
    }
    MAGIC_CHECK(waitpid(child, &status, 0) == child &&
                WIFSIGNALED(status) && WTERMSIG(status) == SIGPIPE);
    MAGIC_CHECK(close(w_cross) == 0);

    /* 8. Flag regressions for same-owner anonymous pipe reopen. */
    MAGIC_CHECK(pipe2(ends, O_NONBLOCK) == 0);
    snprintf(procfd, sizeof(procfd), "/proc/self/fd/%d", ends[0]);
    int w_app = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY | O_APPEND, 0);
    MAGIC_CHECK(w_app >= 0);
    fl = fcntl(w_app, F_GETFL);
    MAGIC_CHECK(fl >= 0 && (fl & O_APPEND) == O_APPEND && (fl & O_ACCMODE) == O_WRONLY);
    MAGIC_CHECK(fcntl(w_app, F_SETFL, fl & ~O_APPEND) == 0);
    fl = fcntl(w_app, F_GETFL);
    MAGIC_CHECK(fl >= 0 && (fl & O_APPEND) == 0);
    MAGIC_CHECK(close(w_app) == 0);

    errno = 0;
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_DIRECT, 0) == -1 &&
                errno == EINVAL);
    errno = 0;
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY | O_DIRECT, 0) == -1 &&
                errno == EINVAL);
    int r_trunc = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_TRUNC, 0);
    MAGIC_CHECK(r_trunc >= 0 && close(r_trunc) == 0);
    /* Pass raw kernel access-mode bits 3 directly: musl O_ACCMODE includes O_PATH. */
    errno = 0;
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, procfd, 3, 0) == -1 && errno == EINVAL);
    errno = 0;
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_CREAT | O_EXCL, 0600) == -1 &&
                errno == EEXIST);
    errno = 0;
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_NOFOLLOW, 0) == -1 &&
                errno == ELOOP);
    errno = 0;
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_DIRECTORY, 0) == -1 &&
                errno == ENOTDIR);
    int r_coe = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_CLOEXEC, 0);
    MAGIC_CHECK(r_coe >= 0 && fcntl(r_coe, F_GETFD) == FD_CLOEXEC && close(r_coe) == 0);
    int r_nocoe = (int)syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY, 0);
    MAGIC_CHECK(r_nocoe >= 0 && fcntl(r_nocoe, F_GETFD) == 0 && close(r_nocoe) == 0);
    MAGIC_CHECK(close(ends[0]) == 0 && close(ends[1]) == 0);

    return 0;
}

static int check_pipe_reopen_dac(const char *path)
{
    MAGIC_CHECK(setresgid(65534, 65534, 65534) == 0);
    MAGIC_CHECK(setresuid(65534, 65534, 65534) == 0);
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, path, O_RDONLY | O_NONBLOCK, 0) == -1 &&
                errno == EACCES);
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, path, O_WRONLY | O_NONBLOCK, 0) == -1 &&
                errno == EACCES);
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, path, O_RDONLY | O_TRUNC | O_NONBLOCK, 0) == -1 &&
                errno == EACCES);
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, path, 3 | O_NONBLOCK, 0) == -1 &&
                errno == EACCES);
    int fd = (int)syscall(SYS_openat, AT_FDCWD, path, O_PATH, 0);
    MAGIC_CHECK(fd >= 0 && close(fd) == 0);
    return 0;
}

static int check_magic_pipe(void)
{
    int ends[2];
    const unsigned creator_uid = 1234, creator_gid = 1235;
    syscall(SYS_setfsgid, creator_gid);
    syscall(SYS_setfsuid, creator_uid);
    MAGIC_CHECK(pipe2(ends, O_NONBLOCK) == 0);
    syscall(SYS_setfsuid, 0);
    syscall(SYS_setfsgid, 0);
    char path[64], nested[80], text[128], byte;
    snprintf(path, sizeof(path), "/proc/self/fd/%d", ends[1]);
    MAGIC_CHECK(readlink_to(path, text, sizeof(text)) == 0 && !strncmp(text, "pipe:[", 6));
    snprintf(nested, sizeof(nested), "%s/child", path);
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, nested, O_PATH, 0) == -1 && errno == ENOTDIR);
    int reader = (int)syscall(SYS_openat, AT_FDCWD, path, O_RDONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(reader >= 0 && write(ends[1], "x", 1) == 1);
    MAGIC_CHECK(read(reader, &byte, 1) == 1 && byte == 'x' && close(reader) == 0);
    int pathfd = (int)syscall(SYS_openat, AT_FDCWD, path, O_PATH, 0);
    MAGIC_CHECK(pathfd >= 0 && write(pathfd, "x", 1) == -1 && errno == EBADF);
    struct stat before, after;
    MAGIC_CHECK(fstat(ends[0], &before) == 0 && fstat(pathfd, &after) == 0);
    MAGIC_CHECK(S_ISFIFO(after.st_mode) && before.st_ino == after.st_ino);
    struct stat followed, link_stat;
    MAGIC_CHECK(fstatat(AT_FDCWD, path, &followed, 0) == 0);
    MAGIC_CHECK(S_ISFIFO(followed.st_mode) && followed.st_ino == before.st_ino &&
                followed.st_dev == before.st_dev);
    MAGIC_CHECK(fstatat(AT_FDCWD, path, &link_stat, AT_SYMLINK_NOFOLLOW) == 0 &&
                S_ISLNK(link_stat.st_mode));
    MAGIC_CHECK(syscall(SYS_faccessat, AT_FDCWD, path, F_OK) == 0);
    int linkfd = (int)syscall(SYS_openat, AT_FDCWD, path, O_PATH | O_NOFOLLOW, 0);
    MAGIC_CHECK(linkfd >= 0 && fstat(linkfd, &after) == 0 && S_ISLNK(after.st_mode) &&
                after.st_ino == link_stat.st_ino && close(linkfd) == 0);
    pid_t child = fork();
    MAGIC_CHECK(child >= 0);
    if (child == 0)
        _exit(check_pipe_reopen_dac(path));
    int status;
    MAGIC_CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status));
    MAGIC_CHECK(before.st_uid == creator_uid && before.st_gid == creator_gid &&
                (before.st_mode & 0777) == 0600);
    MAGIC_CHECK(WEXITSTATUS(status) == 0);
    MAGIC_CHECK(check_pipe_reopen_without_partner() == 0);
    MAGIC_CHECK(close(ends[1]) == 0);
    /* A path reference must not count as an open writer. A nonblocking
       reader observes EOF, rather than EAGAIN, even with pathfd still open. */
    MAGIC_CHECK(read(ends[0], &byte, 1) == 0);
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, path, O_PATH, 0) == -1 && errno == ENOENT);
    close(pathfd);
    close(ends[0]);
#ifdef SYS_eventfd2
    int event = (int)syscall(SYS_eventfd2, 0, 0);
    MAGIC_CHECK(event >= 0);
    snprintf(path, sizeof(path), "/proc/self/fd/%d", event);
    MAGIC_CHECK(lstat(path, &after) == 0 && S_ISLNK(after.st_mode));
    MAGIC_CHECK((after.st_mode & 0777) == 0700 && after.st_size == 64);
    close(event);
#endif
    return 0;
}

struct small_dirent {
    uint64_t inode;
    int64_t cookie;
    uint16_t length;
    uint8_t type;
    char name[11];
};

static int check_live_inode(const char *parent, const char *name, int link, ino_t *ino)
{
    int dir = open(parent, O_RDONLY | O_DIRECTORY);
    MAGIC_CHECK(dir >= 0);
    int flags = link ? O_PATH | O_NOFOLLOW : O_RDONLY | O_DIRECTORY;
    int a = openat(dir, name, flags);
    int b = openat(dir, name, flags);
    struct stat first, second, fresh;
    MAGIC_CHECK(a >= 0 && b >= 0 && fstat(a, &first) == 0 && fstat(b, &second) == 0);
    MAGIC_CHECK(fstatat(dir, name, &fresh, link ? AT_SYMLINK_NOFOLLOW : 0) == 0);
    MAGIC_CHECK(first.st_ino == second.st_ino && second.st_ino == fresh.st_ino);
    union {
        uint64_t align;
        char bytes[4096];
    } buffer;
    int found = 0;
    while (!found) {
        long length = syscall(SYS_getdents64, dir, buffer.bytes, sizeof(buffer.bytes));
        MAGIC_CHECK(length > 0);
        for (long offset = 0; offset < length;) {
            const struct small_dirent *entry = (const void *)(buffer.bytes + offset);
            MAGIC_CHECK(entry->length > 0 && entry->length <= length - offset);
            if (!strcmp(entry->name, name)) {
                MAGIC_CHECK(entry->inode == fresh.st_ino);
                found = 1;
                break;
            }
            offset += entry->length;
        }
    }
    *ino = fresh.st_ino;
    close(b);
    close(a);
    close(dir);
    return 0;
}

static int check_live_proc_inodes(void)
{
    char pid[24], tid[24], parent[64], name[24];
    snprintf(pid, sizeof(pid), "%d", getpid());
    snprintf(tid, sizeof(tid), "%ld", syscall(SYS_gettid));
    ino_t inode, prior_fd = 0, reused_fd = 0;
    int failed = check_live_inode("/proc", pid, 0, &inode);
    snprintf(parent, sizeof(parent), "/proc/%s/task", pid);
    failed |= check_live_inode(parent, tid, 0, &inode);
    failed |= check_live_inode("/proc/self/ns", "mnt", 1, &inode);

    int source = open("/dev/null", O_RDONLY);
    MAGIC_CHECK(source >= 0);
    int slot = dup(source);
    MAGIC_CHECK(slot >= 0);
    snprintf(parent, sizeof(parent), "/proc/%s/fd", pid);
    snprintf(name, sizeof(name), "%d", slot);
    failed |= check_live_inode(parent, name, 1, &prior_fd);
    struct stat st;
    int dir = open(parent, O_RDONLY | O_DIRECTORY);
    MAGIC_CHECK(dir >= 0 && close(slot) == 0);
    MAGIC_CHECK(fstatat(dir, name, &st, AT_SYMLINK_NOFOLLOW) == -1 && errno == ENOENT);
    /* Even reusing the slot for the same open file creates a new proc entry. */
    MAGIC_CHECK(dup2(source, slot) == slot);
    failed |= check_live_inode(parent, name, 1, &reused_fd);
    MAGIC_CHECK(prior_fd != reused_fd);
    close(dir);
    close(slot);
    close(source);
    return failed;
}

static int check_unix_magic_paths(void)
{
    char tmp[PATH_MAX];
    int failed = 1, created = 0, cwd = -1, dir = -1, entered = 0;
    int listener = -1, client = -1, accepted = -1, receiver = -1, sender = -1;
    int stream_bound = 0, dgram_bound = 0;
    FIXTURE_CHECK(test_workspace_path(tmp, sizeof(tmp), "proc-unix-XXXXXX") == 0);
    FIXTURE_CHECK((created = mkdtemp(tmp) != NULL));
    cwd = open(".", O_RDONLY | O_DIRECTORY);
    dir = open(tmp, O_RDONLY | O_DIRECTORY);
    FIXTURE_CHECK(cwd >= 0 && dir >= 0 && (entered = fchdir(dir) == 0));
    struct sockaddr_un stream = {.sun_family = AF_UNIX, .sun_path = "/proc/self/cwd/stream"};
    struct sockaddr_un peer = {.sun_family = AF_UNIX};
    snprintf(peer.sun_path, sizeof(peer.sun_path), "/proc/self/fd/%d/stream", dir);
    listener = socket(AF_UNIX, SOCK_STREAM, 0);
    client = socket(AF_UNIX, SOCK_STREAM, 0);
    FIXTURE_CHECK(listener >= 0 && client >= 0);
    mode_t mask = umask(0027);
    stream_bound = bind(listener, (struct sockaddr *)&stream, sizeof(stream)) == 0;
    umask(mask);
    FIXTURE_CHECK(stream_bound);
    struct stat st;
    FIXTURE_CHECK(stat("stream", &st) == 0 && S_ISSOCK(st.st_mode) &&
                (st.st_mode & 0777) == 0750 && st.st_uid == geteuid() && st.st_gid == getegid());
    FIXTURE_CHECK(listen(listener, 1) == 0 && connect(client, (struct sockaddr *)&peer, sizeof(peer)) == 0);
    accepted = accept4(listener, NULL, NULL, SOCK_NONBLOCK);
    char byte;
    FIXTURE_CHECK(accepted >= 0 && write(client, "s", 1) == 1);
    FIXTURE_CHECK(read(accepted, &byte, 1) == 1 && byte == 's');
    FIXTURE_CHECK(close_owned(&accepted) == 0);
    FIXTURE_CHECK(close_owned(&client) == 0);
    FIXTURE_CHECK(close_owned(&listener) == 0);
    FIXTURE_CHECK(unlink("stream") == 0);
    stream_bound = 0;

    struct sockaddr_un dgram = {.sun_family = AF_UNIX, .sun_path = "/proc/self/cwd/dgram"};
    int len = snprintf(peer.sun_path, sizeof(peer.sun_path), "/proc/self/root%s/dgram", tmp);
    FIXTURE_CHECK(len > 0 && (size_t)len < sizeof(peer.sun_path));
    receiver = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    sender = socket(AF_UNIX, SOCK_DGRAM, 0);
    FIXTURE_CHECK(receiver >= 0 && sender >= 0);
    FIXTURE_CHECK((dgram_bound = bind(receiver, (struct sockaddr *)&dgram, sizeof(dgram)) == 0));
    FIXTURE_CHECK(sendto(sender, "d", 1, 0, (struct sockaddr *)&peer, sizeof(peer)) == 1);
    FIXTURE_CHECK(recv(receiver, &byte, 1, 0) == 1 && byte == 'd');
    failed = 0;
cleanup:
    fixture_release(close_owned(&sender), "close datagram sender", &failed);
    fixture_release(close_owned(&receiver), "close datagram receiver", &failed);
    if (dgram_bound) fixture_release(unlinkat(dir, "dgram", 0), "remove datagram socket", &failed);
    fixture_release(close_owned(&accepted), "close accepted stream", &failed);
    fixture_release(close_owned(&client), "close stream client", &failed);
    fixture_release(close_owned(&listener), "close stream listener", &failed);
    if (stream_bound) fixture_release(unlinkat(dir, "stream", 0), "remove stream socket", &failed);
    if (entered) fixture_release(fchdir(cwd), "restore cwd after socket fixture", &failed);
    fixture_release(close_owned(&dir), "close socket fixture directory", &failed);
    fixture_release(close_owned(&cwd), "close saved cwd", &failed);
    if (created) fixture_release(rmdir(tmp), "remove socket fixture", &failed);
    return failed;
}

static int check_proc_continuation(void)
{
    int dir = open("/proc/self/fd", O_RDONLY | O_DIRECTORY);
    int first = fcntl(dir, F_DUPFD_CLOEXEC, 80);
    int next = fcntl(dir, F_DUPFD_CLOEXEC, 80);
    MAGIC_CHECK(dir >= 0 && first >= 80 && next > first);
    int seen_first = 0, seen_next = 0;
    struct small_dirent entry;
    while (1) {
        long n = syscall(SYS_getdents64, dir, &entry, sizeof(entry));
        MAGIC_CHECK(n >= 0);
        if (n == 0) break;
        MAGIC_CHECK(entry.length == n && entry.length <= sizeof(entry));
        if (entry.name[0] == '.') continue;
        int fd = atoi(entry.name);
        if (fd == first) {
            MAGIC_CHECK(!seen_first);
            seen_first = 1;
            MAGIC_CHECK(close(first) == 0);
        } else if (fd == next) {
            MAGIC_CHECK(seen_first && !seen_next);
            seen_next = 1;
        }
    }
    MAGIC_CHECK(seen_first && seen_next);
    close(next); close(dir);

    int held[2];
    MAGIC_CHECK(pipe(held) == 0);
    pid_t child = fork();
    MAGIC_CHECK(child >= 0);
    if (child == 0) {
        close(held[1]);
        char ignored;
        _exit(read(held[0], &ignored, 1) > 0);
    }
    close(held[0]);
    char name[64];
    snprintf(name, sizeof(name), "/proc/%d", child);
    int stale = open(name, O_RDONLY | O_DIRECTORY);
    close(held[1]);
    MAGIC_CHECK(stale >= 0 && waitpid(child, NULL, 0) == child);
    MAGIC_CHECK(syscall(SYS_openat, stale, "status", O_RDONLY, 0) == -1 && errno == ENOENT);
    close(stale);
    return 0;
}

static int assert_cwd_matches(const char *expected, const char *context)
{
    char buf[PATH_MAX];
    char cwd[PATH_MAX];

    if (getcwd(cwd, sizeof(cwd)) == NULL) {
        fprintf(stderr, "FAIL: %s: getcwd: %s\n", context, strerror(errno));
        return -1;
    }
    if (strcmp(cwd, expected) != 0) {
        fprintf(stderr, "FAIL: %s: getcwd='%s' (expected '%s')\n", context, cwd, expected);
        return -1;
    }
    if (readlink_to("/proc/self/cwd", buf, sizeof(buf)) < 0) return -1;
    if (strcmp(buf, expected) != 0) {
        fprintf(stderr, "FAIL: %s: /proc/self/cwd -> '%s' (expected '%s')\n",
                context, buf, expected);
        return -1;
    }
    return 0;
}

struct clone_fs_args {
    int ready_write;
    int go_read;
    const char *initial_dir;
    const char *target_dir;
};

static int clone_fs_child(void *arg)
{
    struct clone_fs_args *ctx = arg;
    int failed = 0;

    if (assert_cwd_matches(ctx->initial_dir, "CLONE_FS child before parent fchdir") < 0) {
        failed = 1;
    }
    char ready = failed ? 'F' : 'R';
    if (write(ctx->ready_write, &ready, 1) != 1) {
        failed = 1;
    }
    close(ctx->ready_write);

    char go = 0;
    if (read(ctx->go_read, &go, 1) != 1 || go != 'G') {
        failed = 1;
    }
    close(ctx->go_read);

    if (!failed) {
        if (assert_cwd_matches(ctx->target_dir, "CLONE_FS child after parent fchdir") < 0) {
            failed = 1;
        }
    }
    if (!failed) {
        struct stat st;
        if (stat("/proc/self/cwd", &st) != 0 || !S_ISDIR(st.st_mode)) {
            fprintf(stderr, "FAIL: stat(/proc/self/cwd) failed in CLONE_FS child: %s\n",
                    strerror(errno));
            failed = 1;
        } else if (chdir("/proc/self/cwd") != 0) {
            fprintf(stderr, "FAIL: chdir(/proc/self/cwd) failed in CLONE_FS child: %s\n",
                    strerror(errno));
            failed = 1;
        }
    }
    return failed;
}

static int test_fchdir_clone_fs(const char *initial_dir, const char *target_dir, int target_fd)
{
    int ready_pipe[2] = {-1, -1};
    int go_pipe[2] = {-1, -1};
    unsigned char *stack = malloc(1 << 20);
    int failed = 0;

    if (!stack || pipe(ready_pipe) != 0 || pipe(go_pipe) != 0) {
        perror("FAIL: prepare CLONE_FS fchdir test");
        failed = 1;
        goto cleanup;
    }

    struct clone_fs_args args = {
        .ready_write = ready_pipe[1],
        .go_read = go_pipe[0],
        .initial_dir = initial_dir,
        .target_dir = target_dir,
    };

    fflush(NULL);
    pid_t child = clone(clone_fs_child, stack + (1 << 20), CLONE_FS | SIGCHLD, &args);
    if (child < 0) {
        perror("FAIL: clone(CLONE_FS | SIGCHLD)");
        failed = 1;
        goto cleanup;
    }
    close(ready_pipe[1]);
    ready_pipe[1] = -1;
    close(go_pipe[0]);
    go_pipe[0] = -1;

    char ready = 0;
    if (read(ready_pipe[0], &ready, 1) != 1 || ready != 'R') {
        fprintf(stderr, "FAIL: CLONE_FS child did not reach ready state (got '%c')\n", ready);
        failed = 1;
    }
    if (!failed && syscall(SYS_fchdir, target_fd) != 0) {
        perror("FAIL: parent fchdir during CLONE_FS test");
        failed = 1;
    }
    if (!failed && assert_cwd_matches(target_dir, "parent after CLONE_FS fchdir") < 0) {
        failed = 1;
    }
    if (!failed) {
        char proc_child_cwd[64];
        char buf[PATH_MAX];
        snprintf(proc_child_cwd, sizeof(proc_child_cwd), "/proc/%d/cwd", (int)child);
        if (readlink_to(proc_child_cwd, buf, sizeof(buf)) < 0) {
            failed = 1;
        } else if (strcmp(buf, target_dir) != 0) {
            fprintf(stderr, "FAIL: %s -> '%s' after parent fchdir (expected '%s')\n",
                    proc_child_cwd, buf, target_dir);
            failed = 1;
        }
    }

    char go = failed ? 'X' : 'G';
    if (write(go_pipe[1], &go, 1) != 1) {
        perror("FAIL: signal CLONE_FS child");
        failed = 1;
    }
    close(go_pipe[1]);
    go_pipe[1] = -1;

    int status = 0;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: CLONE_FS child failed after shared fchdir\n");
        failed = 1;
    }

cleanup:
    if (ready_pipe[0] >= 0) close(ready_pipe[0]);
    if (ready_pipe[1] >= 0) close(ready_pipe[1]);
    if (go_pipe[0] >= 0) close(go_pipe[0]);
    if (go_pipe[1] >= 0) close(go_pipe[1]);
    free(stack);
    return failed;
}

static int test_fchdir_deleted_dir(const char *base_dir)
{
    char del_dir[PATH_MAX];
    char expected[PATH_MAX + 16];
    char buf[PATH_MAX + 16];
    int del_fd = -1;
    int failed = 0;
    int exists = 0;

    snprintf(del_dir, sizeof(del_dir), "%s/deleted-dir", base_dir);
    snprintf(expected, sizeof(expected), "%s/deleted-dir (deleted)", base_dir);

    if (mkdir(del_dir, 0755) != 0) {
        perror("FAIL: mkdir deleted-dir");
        return 1;
    }
    exists = 1;
    del_fd = open(del_dir, O_RDONLY | O_DIRECTORY);
    if (del_fd < 0) {
        perror("FAIL: open deleted-dir");
        failed = 1;
        goto cleanup;
    }
    if (rmdir(del_dir) != 0) {
        perror("FAIL: rmdir deleted-dir while fd open");
        failed = 1;
        goto cleanup;
    }
    exists = 0;
    if (syscall(SYS_fchdir, del_fd) != 0) {
        perror("FAIL: fchdir(deleted dir fd)");
        failed = 1;
        goto cleanup;
    }
    if (readlink_to("/proc/self/cwd", buf, sizeof(buf)) < 0) {
        failed = 1;
        goto cleanup;
    }
    if (strcmp(buf, expected) != 0) {
        fprintf(stderr, "FAIL: /proc/self/cwd after rmdir+fchdir -> '%s' (expected '%s')\n",
                buf, expected);
        failed = 1;
        goto cleanup;
    }

    if (mkdir(del_dir, 0755) != 0) {
        perror("FAIL: recreate deleted-dir with same name");
        failed = 1;
        goto cleanup;
    }
    exists = 1;
    if (readlink_to("/proc/self/cwd", buf, sizeof(buf)) < 0) {
        failed = 1;
        goto cleanup;
    }
    if (strcmp(buf, expected) != 0) {
        fprintf(stderr,
                "FAIL: /proc/self/cwd after recreating same name -> '%s' (expected '%s')\n",
                buf, expected);
        failed = 1;
        goto cleanup;
    }

cleanup:
    fixture_release(chdir(base_dir), "restore cwd after deleted-dir fchdir test", &failed);
    fixture_release(close_owned(&del_fd), "close deleted-dir descriptor", &failed);
    if (exists) {
        fixture_release(rmdir(del_dir), "remove deleted-dir fixture", &failed);
    }
    return failed;
}

static int test_cwd_renamed_dir(const char *base_dir)
{
    char old_dir[PATH_MAX];
    char mid_dir[PATH_MAX];
    char new_dir[PATH_MAX];
    char dst_parent[PATH_MAX];
    char moved_dir[PATH_MAX];
    char child_in_moved[PATH_MAX];
    char child_in_new[PATH_MAX];
    char expected_deleted[PATH_MAX + 16];
    char buf[PATH_MAX + 16];
    const char *live_dir = NULL;
    const char *live_child = NULL;
    int dst_parent_created = 0;
    int failed = 0;

    snprintf(old_dir, sizeof(old_dir), "%s/rename-old", base_dir);
    snprintf(mid_dir, sizeof(mid_dir), "%s/rename-mid", base_dir);
    snprintf(new_dir, sizeof(new_dir), "%s/rename-new", base_dir);
    snprintf(dst_parent, sizeof(dst_parent), "%s/rename-dst", base_dir);
    snprintf(moved_dir, sizeof(moved_dir), "%s/rename-dst/final", base_dir);
    snprintf(child_in_moved, sizeof(child_in_moved), "%s/rename-dst/final/child", base_dir);
    snprintf(child_in_new, sizeof(child_in_new), "%s/rename-new/child", base_dir);
    snprintf(expected_deleted, sizeof(expected_deleted), "%s/rename-new (deleted)", base_dir);

    if (mkdir(old_dir, 0755) != 0) {
        perror("FAIL: prepare rename-old directory");
        failed = 1;
        goto cleanup;
    }
    live_dir = old_dir;
    if (mkdir(dst_parent, 0755) != 0) {
        perror("FAIL: prepare rename-dst directory");
        failed = 1;
        goto cleanup;
    }
    dst_parent_created = 1;
    if (chdir(old_dir) != 0) {
        perror("FAIL: chdir(old_dir)");
        failed = 1;
        goto cleanup;
    }
    if (assert_cwd_matches(old_dir, "before renaming cwd") < 0) {
        failed = 1;
        goto cleanup;
    }
    if (rename(old_dir, mid_dir) != 0) {
        perror("FAIL: rename(old_dir, mid_dir)");
        failed = 1;
        goto cleanup;
    }
    live_dir = mid_dir;
    if (assert_cwd_matches(mid_dir, "after first cwd rename") < 0) {
        failed = 1;
        goto cleanup;
    }
    if (rename(mid_dir, new_dir) != 0) {
        perror("FAIL: rename(mid_dir, new_dir)");
        failed = 1;
        goto cleanup;
    }
    live_dir = new_dir;
    if (assert_cwd_matches(new_dir, "after second cwd rename") < 0) {
        failed = 1;
        goto cleanup;
    }
    if (rename(new_dir, moved_dir) != 0) {
        perror("FAIL: move cwd across parent directories");
        failed = 1;
        goto cleanup;
    }
    live_dir = moved_dir;
    if (assert_cwd_matches(moved_dir, "after cross-parent cwd rename") < 0) {
        failed = 1;
        goto cleanup;
    }

    if (mkdir(child_in_moved, 0755) != 0) {
        perror("FAIL: create child directory for ancestor rename");
        failed = 1;
        goto cleanup;
    }
    live_child = child_in_moved;
    if (chdir(child_in_moved) != 0) {
        perror("FAIL: enter child directory for ancestor rename");
        failed = 1;
        goto cleanup;
    }
    if (rename(moved_dir, new_dir) != 0) {
        perror("FAIL: rename ancestor directory of cwd");
        failed = 1;
        goto cleanup;
    }
    live_dir = new_dir;
    live_child = child_in_new;
    if (assert_cwd_matches(child_in_new, "after ancestor directory rename") < 0) {
        failed = 1;
        goto cleanup;
    }
    if (chdir(new_dir) != 0 || rmdir(child_in_new) != 0) {
        perror("FAIL: rmdir renamed cwd child directory");
        failed = 1;
        goto cleanup;
    }
    live_child = NULL;
    if (rmdir(new_dir) != 0) {
        perror("FAIL: rmdir renamed cwd directory");
        failed = 1;
        goto cleanup;
    }
    live_dir = NULL;
    if (readlink_to("/proc/self/cwd", buf, sizeof(buf)) < 0) {
        failed = 1;
        goto cleanup;
    }
    if (strcmp(buf, expected_deleted) != 0) {
        fprintf(stderr, "FAIL: /proc/self/cwd after rename+rmdir -> '%s' (expected '%s')\n",
                buf, expected_deleted);
        failed = 1;
        goto cleanup;
    }

cleanup:
    fixture_release(chdir(base_dir), "restore cwd after rename cwd test", &failed);
    if (live_child != NULL) {
        fixture_release(rmdir(live_child), "remove renamed cwd child fixture", &failed);
    }
    if (live_dir != NULL) {
        fixture_release(rmdir(live_dir), "remove renamed cwd directory fixture", &failed);
    }
    if (dst_parent_created) {
        fixture_release(rmdir(dst_parent), "remove rename destination parent fixture", &failed);
    }
    return failed;
}

static int test_fchdir_unprivileged_eacces(int nox_fd, int nox_path_fd, const char *expected_cwd)
{
    if (geteuid() == 0) {
        if (setgid(65534) != 0 || setuid(65534) != 0) {
            perror("FAIL: drop privileges for fchdir EACCES check");
            return 1;
        }
    }

    errno = 0;
    long ret = syscall(SYS_fchdir, nox_fd);
    int saved_errno = errno;
    if (ret != -1 || saved_errno != EACCES) {
        fprintf(stderr, "FAIL: fchdir(0444 dir) returned %ld errno=%d (expected -1 EACCES)\n",
                ret, saved_errno);
        return 1;
    }

    errno = 0;
    ret = syscall(SYS_fchdir, nox_path_fd);
    saved_errno = errno;
    if (ret != -1 || saved_errno != EACCES) {
        fprintf(stderr,
                "FAIL: fchdir(O_PATH 0444 dir) returned %ld errno=%d (expected -1 EACCES)\n",
                ret, saved_errno);
        return 1;
    }

    if (assert_cwd_matches(expected_cwd, "after failed fchdir EACCES") < 0) return 1;
    return 0;
}

static int test_fchdir(void)
{
    char base[PATH_MAX];
    if (test_workspace_path(base, sizeof(base), "fchdir-XXXXXX") != 0 || mkdtemp(base) == NULL) {
        perror("FAIL: mkdtemp for fchdir");
        return 1;
    }

    int failed = 0;
    int sub_created = 0;
    int nox_created = 0;
    int reg_created = 0;
    int reg_fd = -1;
    int reg_path_fd = -1;
    int sub_fd = -1;
    int base_path_fd = -1;
    int nox_fd = -1;
    int nox_path_fd = -1;
    char sub[PATH_MAX];
    char nox[PATH_MAX];
    char reg[PATH_MAX];

    snprintf(sub, sizeof(sub), "%s/sub", base);
    snprintf(nox, sizeof(nox), "%s/nox", base);
    snprintf(reg, sizeof(reg), "%s/reg", base);

    if (chmod(base, 0755) != 0 || mkdir(sub, 0755) != 0) {
        perror("FAIL: prepare fchdir base/sub directories");
        failed = 1;
        goto cleanup;
    }
    sub_created = 1;
    if (mkdir(nox, 0444) != 0) {
        perror("FAIL: create fchdir nox directory");
        failed = 1;
        goto cleanup;
    }
    nox_created = 1;
    if (chmod(nox, 0444) != 0) {
        perror("FAIL: chmod fchdir nox directory");
        failed = 1;
        goto cleanup;
    }
    reg_fd = open(reg, O_CREAT | O_RDWR, 0644);
    if (reg_fd < 0) {
        perror("FAIL: create fchdir test file");
        failed = 1;
        goto cleanup;
    }
    reg_created = 1;

    if (assert_cwd_matches("/", "before fchdir tests") < 0) {
        failed = 1;
        goto cleanup;
    }

    errno = 0;
    if (syscall(SYS_fchdir, AT_FDCWD) != -1 || errno != EBADF) {
        fprintf(stderr, "FAIL: fchdir(AT_FDCWD) expected EBADF, got errno=%d\n", errno);
        failed = 1;
        goto cleanup;
    }
    errno = 0;
    if (syscall(SYS_fchdir, -1) != -1 || errno != EBADF) {
        fprintf(stderr, "FAIL: fchdir(-1) expected EBADF, got errno=%d\n", errno);
        failed = 1;
        goto cleanup;
    }
    errno = 0;
    if (syscall(SYS_fchdir, reg_fd) != -1 || errno != ENOTDIR) {
        fprintf(stderr, "FAIL: fchdir(regular file) expected ENOTDIR, got errno=%d\n", errno);
        failed = 1;
        goto cleanup;
    }
    reg_path_fd = open(reg, O_PATH);
    if (reg_path_fd < 0) {
        perror("FAIL: open regular file O_PATH");
        failed = 1;
        goto cleanup;
    }
    errno = 0;
    if (syscall(SYS_fchdir, reg_path_fd) != -1 || errno != ENOTDIR) {
        fprintf(stderr, "FAIL: fchdir(O_PATH regular file) expected ENOTDIR, got errno=%d\n",
                errno);
        failed = 1;
        goto cleanup;
    }
    if (assert_cwd_matches("/", "after rejected fchdir calls") < 0) {
        failed = 1;
        goto cleanup;
    }

    sub_fd = open(sub, O_RDONLY | O_DIRECTORY);
    if (sub_fd < 0) {
        perror("FAIL: open sub directory");
        failed = 1;
        goto cleanup;
    }
    if (syscall(SYS_fchdir, sub_fd) != 0) {
        perror("FAIL: fchdir(sub_fd)");
        failed = 1;
        goto cleanup;
    }
    if (assert_cwd_matches(sub, "after fchdir(O_RDONLY|O_DIRECTORY)") < 0) {
        failed = 1;
        goto cleanup;
    }

    fflush(NULL);
    pid_t child = fork();
    if (child == 0) {
        _exit(assert_cwd_matches(sub, "forked child after fchdir") < 0 ? 1 : 0);
    }
    int status = 0;
    if (child < 0 || waitpid(child, &status, 0) != child
        || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: forked child did not observe updated /proc/self/cwd\n");
        failed = 1;
        goto cleanup;
    }

    base_path_fd = open(base, O_PATH | O_DIRECTORY);
    if (base_path_fd < 0) {
        perror("FAIL: open base O_PATH|O_DIRECTORY");
        failed = 1;
        goto cleanup;
    }
    if (syscall(SYS_fchdir, base_path_fd) != 0) {
        perror("FAIL: fchdir(O_PATH|O_DIRECTORY)");
        failed = 1;
        goto cleanup;
    }
    if (assert_cwd_matches(base, "after fchdir(O_PATH|O_DIRECTORY)") < 0) {
        failed = 1;
        goto cleanup;
    }

    if (test_fchdir_clone_fs(base, sub, sub_fd) != 0) {
        failed = 1;
        goto cleanup;
    }
    if (syscall(SYS_fchdir, base_path_fd) != 0) {
        perror("FAIL: restore base cwd after CLONE_FS test");
        failed = 1;
        goto cleanup;
    }
    if (test_fchdir_deleted_dir(base) != 0) {
        failed = 1;
        goto cleanup;
    }
    if (test_cwd_renamed_dir(base) != 0) {
        failed = 1;
        goto cleanup;
    }

    nox_fd = open(nox, O_RDONLY | O_DIRECTORY);
    nox_path_fd = open(nox, O_PATH | O_DIRECTORY);
    if (nox_fd < 0 || nox_path_fd < 0) {
        perror("FAIL: open non-executable dir for fchdir EACCES check");
        failed = 1;
        goto cleanup;
    }

    fflush(NULL);
    child = fork();
    if (child == 0) {
        _exit(test_fchdir_unprivileged_eacces(nox_fd, nox_path_fd, base));
    }
    status = 0;
    if (child < 0 || waitpid(child, &status, 0) != child
        || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: fchdir EACCES permission check failed\n");
        failed = 1;
        goto cleanup;
    }
    printf("INFO: fchdir validates fd/type/permission and updates /proc/self/cwd\n");

cleanup:
    fixture_release(close_owned(&nox_fd), "close fchdir nox descriptor", &failed);
    fixture_release(close_owned(&nox_path_fd), "close fchdir nox O_PATH descriptor", &failed);
    fixture_release(close_owned(&reg_fd), "close fchdir reg descriptor", &failed);
    fixture_release(close_owned(&reg_path_fd), "close fchdir reg O_PATH descriptor", &failed);
    fixture_release(close_owned(&sub_fd), "close fchdir sub descriptor", &failed);
    fixture_release(close_owned(&base_path_fd), "close fchdir base O_PATH descriptor", &failed);
    fixture_release(chdir("/"), "restore cwd to / after fchdir tests", &failed);
    if (reg_created) {
        fixture_release(unlink(reg), "remove fchdir reg fixture", &failed);
    }
    if (nox_created) {
        fixture_release(chmod(nox, 0755), "restore fchdir nox mode", &failed);
        fixture_release(rmdir(nox), "remove fchdir nox fixture", &failed);
    }
    if (sub_created) {
        fixture_release(rmdir(sub), "remove fchdir sub fixture", &failed);
    }
    fixture_release(rmdir(base), "remove fchdir base fixture", &failed);
    return failed;
}

#ifndef O_TMPFILE
#define O_TMPFILE (020000000 | O_DIRECTORY)
#endif

static int openat2_expect_err(int dfd, const char *path, uint64_t flags,
                              uint64_t mode, uint64_t resolve, int expected,
                              const char *label)
{
    struct raw_open_how how = { .flags = flags, .mode = mode, .resolve = resolve };
    errno = 0;
    long fd = syscall(SYS_openat2, dfd, path, &how, sizeof(how));
    if (fd != -1 || errno != expected) {
        fprintf(stderr, "FAIL: openat2(%s): fd=%ld errno=%d (%s), expected %d (%s)\n",
                label, fd, errno, strerror(errno), expected, strerror(expected));
        if (fd >= 0) {
            close((int)fd);
        }
        return 1;
    }
    return 0;
}

static int check_openat2_resolve_cached(void)
{
    char tmp[PATH_MAX];
    char sock_path[PATH_MAX];
    int failed = 1;
    int created = 0, sub_created = 0, file_created = 0, inner_created = 0;
    int secret_created = 0, sym_file_created = 0, sym_dir_created = 0;
    int sym_dangle_created = 0, loop_a_created = 0, loop_b_created = 0;
    int sock_bound = 0;
    int base = -1, fd = -1, procfd = -1, sock_fd = -1;

    FIXTURE_CHECK(test_workspace_path(tmp, sizeof(tmp), "openat2-cached-XXXXXX") == 0);
    FIXTURE_CHECK((created = mkdtemp(tmp) != NULL));
    FIXTURE_CHECK(chmod(tmp, 0755) == 0);
    base = open(tmp, O_RDONLY | O_DIRECTORY);
    FIXTURE_CHECK(base >= 0);

    FIXTURE_CHECK((sub_created = mkdirat(base, "sub", 0755) == 0));

    fd = openat(base, "file", O_RDWR | O_CREAT | O_EXCL, 0644);
    FIXTURE_CHECK(fd >= 0);
    file_created = 1;
    FIXTURE_CHECK(write(fd, "cached-ok", 9) == 9);
    FIXTURE_CHECK(close_owned(&fd) == 0);

    fd = openat(base, "sub/inner", O_RDWR | O_CREAT | O_EXCL, 0644);
    FIXTURE_CHECK(fd >= 0);
    inner_created = 1;
    FIXTURE_CHECK(write(fd, "inner", 5) == 5);
    FIXTURE_CHECK(close_owned(&fd) == 0);

    fd = openat(base, "secret", O_RDWR | O_CREAT | O_EXCL, 0000);
    FIXTURE_CHECK(fd >= 0);
    secret_created = 1;
    FIXTURE_CHECK(close_owned(&fd) == 0);

    FIXTURE_CHECK((sym_file_created = symlinkat("file", base, "sym_file") == 0));
    FIXTURE_CHECK((sym_dir_created = symlinkat("sub", base, "sym_dir") == 0));
    FIXTURE_CHECK((sym_dangle_created = symlinkat("no-such-target", base, "sym_dangle") == 0));
    FIXTURE_CHECK((loop_a_created = symlinkat("loop_b", base, "loop_a") == 0));
    FIXTURE_CHECK((loop_b_created = symlinkat("loop_a", base, "loop_b") == 0));

    sock_fd = socket(AF_UNIX, SOCK_STREAM, 0);
    FIXTURE_CHECK(sock_fd >= 0);
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    int sn = snprintf(sock_path, sizeof(sock_path), "%s/sock", tmp);
    FIXTURE_CHECK(sn > 0 && (size_t)sn < sizeof(addr.sun_path));
    memcpy(addr.sun_path, sock_path, (size_t)sn + 1);
    FIXTURE_CHECK((sock_bound = bind(sock_fd, (struct sockaddr *)&addr, sizeof(addr)) == 0));

    /* Warm all entries into the VFS dentry cache. */
    struct stat file_st, inner_st, sub_st, st;
    FIXTURE_CHECK(fstatat(base, "file", &file_st, 0) == 0);
    FIXTURE_CHECK(fstatat(base, "sub", &sub_st, 0) == 0);
    FIXTURE_CHECK(fstatat(base, "sub/inner", &inner_st, 0) == 0);
    FIXTURE_CHECK(fstatat(base, "secret", &st, 0) == 0);
    FIXTURE_CHECK(fstatat(base, "sym_file", &st, AT_SYMLINK_NOFOLLOW) == 0);
    FIXTURE_CHECK(fstatat(base, "sym_dir", &st, AT_SYMLINK_NOFOLLOW) == 0);
    FIXTURE_CHECK(fstatat(base, "sym_dangle", &st, AT_SYMLINK_NOFOLLOW) == 0);
    FIXTURE_CHECK(fstatat(base, "loop_a", &st, AT_SYMLINK_NOFOLLOW) == 0);
    FIXTURE_CHECK(fstatat(base, "loop_b", &st, AT_SYMLINK_NOFOLLOW) == 0);
    FIXTURE_CHECK(fstatat(base, "sock", &st, 0) == 0);

    /* 1. Warmed regular file, directory, O_PATH, and scoped/flag combinations succeed. */
    struct raw_open_how how;
    char data[16];

    how = (struct raw_open_how){ .flags = O_RDONLY, .resolve = WALK_CACHED };
    fd = (int)syscall(SYS_openat2, base, "file", &how, sizeof(how));
    FIXTURE_CHECK(fd >= 0);
    memset(data, 0, sizeof(data));
    FIXTURE_CHECK(read(fd, data, 9) == 9 && memcmp(data, "cached-ok", 9) == 0);
    FIXTURE_CHECK(fstat(fd, &st) == 0 && st.st_ino == file_st.st_ino && st.st_dev == file_st.st_dev);
    FIXTURE_CHECK(close_owned(&fd) == 0);

    how = (struct raw_open_how){ .flags = O_RDWR, .resolve = WALK_CACHED };
    fd = (int)syscall(SYS_openat2, base, "file", &how, sizeof(how));
    FIXTURE_CHECK(fd >= 0 && close_owned(&fd) == 0);

    how = (struct raw_open_how){ .flags = O_PATH, .resolve = WALK_CACHED };
    fd = (int)syscall(SYS_openat2, base, "file", &how, sizeof(how));
    FIXTURE_CHECK(fd >= 0 && fstat(fd, &st) == 0 && st.st_ino == file_st.st_ino);
    FIXTURE_CHECK(close_owned(&fd) == 0);

    how = (struct raw_open_how){ .flags = O_RDONLY | O_DIRECTORY, .resolve = WALK_CACHED };
    fd = (int)syscall(SYS_openat2, base, "sub", &how, sizeof(how));
    FIXTURE_CHECK(fd >= 0 && fstat(fd, &st) == 0 && st.st_ino == sub_st.st_ino);
    FIXTURE_CHECK(close_owned(&fd) == 0);

    how = (struct raw_open_how){ .flags = O_RDONLY, .resolve = WALK_CACHED };
    fd = (int)syscall(SYS_openat2, base, "sub/../file", &how, sizeof(how));
    FIXTURE_CHECK(fd >= 0 && fstat(fd, &st) == 0 && st.st_ino == file_st.st_ino);
    FIXTURE_CHECK(close_owned(&fd) == 0);

    const struct { const char *path; uint64_t resolve; ino_t ino; } ok_cases[] = {
        { "sub/inner", WALK_CACHED | WALK_BENEATH, inner_st.st_ino },
        { "/../file", WALK_CACHED | WALK_IN_ROOT, file_st.st_ino },
        { "sub/inner", WALK_CACHED | WALK_NO_XDEV, inner_st.st_ino },
        { "file", WALK_CACHED | WALK_NO_SYMLINKS | WALK_NO_MAGICLINKS, file_st.st_ino },
        { "sym_file", WALK_CACHED, file_st.st_ino },
        { "sym_dir/inner", WALK_CACHED, inner_st.st_ino },
    };
    for (size_t i = 0; i < sizeof(ok_cases) / sizeof(ok_cases[0]); ++i) {
        how = (struct raw_open_how){ .flags = O_RDONLY, .resolve = ok_cases[i].resolve };
        fd = (int)syscall(SYS_openat2, base, ok_cases[i].path, &how, sizeof(how));
        if (fd < 0 || fstat(fd, &st) != 0 || st.st_ino != ok_cases[i].ino) {
            fprintf(stderr, "FAIL: openat2(%s, resolve=%#llx): fd=%d errno=%d\n",
                    ok_cases[i].path, (unsigned long long)ok_cases[i].resolve, fd, errno);
            goto cleanup;
        }
        FIXTURE_CHECK(close_owned(&fd) == 0);
    }

    how = (struct raw_open_how){ .flags = O_PATH | O_NOFOLLOW, .resolve = WALK_CACHED | WALK_NO_SYMLINKS };
    fd = (int)syscall(SYS_openat2, base, "sym_file", &how, sizeof(how));
    FIXTURE_CHECK(fd >= 0 && fstat(fd, &st) == 0 && S_ISLNK(st.st_mode));
    FIXTURE_CHECK(close_owned(&fd) == 0);

    how = (struct raw_open_how){ .flags = O_PATH, .resolve = WALK_CACHED };
    fd = (int)syscall(SYS_openat2, base, "sock", &how, sizeof(how));
    FIXTURE_CHECK(fd >= 0 && fstat(fd, &st) == 0 && S_ISSOCK(st.st_mode));
    FIXTURE_CHECK(close_owned(&fd) == 0);

    /* 2. Post-hit type, symlink, scope, and permission errors match Linux. */
    FIXTURE_CHECK(openat2_expect_err(base, "sub", O_RDWR, 0, WALK_CACHED, EISDIR, "O_RDWR dir") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "file", O_RDONLY | O_DIRECTORY, 0, WALK_CACHED, ENOTDIR, "O_DIRECTORY file") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "sym_file/", O_RDONLY, 0, WALK_CACHED, ENOTDIR, "trailing slash symlink-to-file") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "sym_file", O_RDONLY | O_NOFOLLOW, 0, WALK_CACHED, ELOOP, "O_NOFOLLOW symlink") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "sym_file", O_RDONLY, 0, WALK_CACHED | WALK_NO_SYMLINKS, ELOOP, "NO_SYMLINKS symlink") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "loop_a", O_RDONLY, 0, WALK_CACHED, ELOOP, "symlink loop") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "sock", O_RDONLY, 0, WALK_CACHED, ENXIO, "unix socket O_RDONLY") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "/tmp", O_RDONLY, 0, WALK_CACHED | WALK_BENEATH, EXDEV, "BENEATH abs path") == 0);
    FIXTURE_CHECK(openat2_expect_err(-1, "/tmp", O_RDONLY, 0, WALK_CACHED | WALK_BENEATH, EXDEV, "BENEATH abs bad dirfd") == 0);

    if (geteuid() == 0) {
        fflush(NULL);
        pid_t child = fork();
        FIXTURE_CHECK(child >= 0);
        if (child == 0) {
            if (setgid(65534) != 0 || setuid(65534) != 0) _exit(1);
            _exit(openat2_expect_err(base, "secret", O_RDONLY, 0, WALK_CACHED, EACCES, "non-root EACCES") == 0 ? 0 : 2);
        }
        int status = 0;
        FIXTURE_CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    } else {
        FIXTURE_CHECK(openat2_expect_err(base, "secret", O_RDONLY, 0, WALK_CACHED, EACCES, "mode 0000 EACCES") == 0);
    }

    /* 3. Cache misses, dangling symlinks, and procfs magic links return EAGAIN. */
    FIXTURE_CHECK(openat2_expect_err(base, "missing-entry", O_RDONLY, 0, WALK_CACHED, EAGAIN, "missing entry") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "sym_dangle", O_RDONLY, 0, WALK_CACHED, EAGAIN, "dangling symlink") == 0);

    procfd = open("/proc/self/fd", O_RDONLY | O_DIRECTORY);
    FIXTURE_CHECK(procfd >= 0);
    char rel_proc[64];
    snprintf(rel_proc, sizeof(rel_proc), "%d/file", base);
    FIXTURE_CHECK(openat2_expect_err(procfd, rel_proc, O_RDONLY, 0, WALK_CACHED, EAGAIN, "proc magic link") == 0);
    FIXTURE_CHECK(openat2_expect_err(procfd, rel_proc, O_RDONLY, 0, WALK_CACHED | WALK_NO_MAGICLINKS, EAGAIN, "proc magic link NO_MAGICLINKS") == 0);
    FIXTURE_CHECK(close_owned(&procfd) == 0);

    /* 4. Mutating/blocking open flags return EAGAIN with no side effects,
     *    respecting Linux build_open_flags() vs getname()/dfd error priority. */
    FIXTURE_CHECK(openat2_expect_err(base, "never-created", O_CREAT | O_RDONLY, 0644, WALK_CACHED, EAGAIN, "O_CREAT missing") == 0);
    errno = 0;
    FIXTURE_CHECK(fstatat(base, "never-created", &st, 0) == -1 && errno == ENOENT);

    FIXTURE_CHECK(openat2_expect_err(base, "file", O_CREAT | O_RDONLY, 0644, WALK_CACHED, EAGAIN, "O_CREAT existing") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "file", O_TRUNC | O_RDWR, 0, WALK_CACHED, EAGAIN, "O_TRUNC existing") == 0);
    FIXTURE_CHECK(fstatat(base, "file", &st, 0) == 0 && st.st_size == 9);
    FIXTURE_CHECK(openat2_expect_err(base, "sub", O_TMPFILE | O_RDWR, 0600, WALK_CACHED, EAGAIN, "O_TMPFILE") == 0);

    /* build_open_flags() EAGAIN precedes path EFAULT and dirfd EBADF. */
    FIXTURE_CHECK(openat2_expect_err(base, NULL, O_CREAT | O_RDONLY, 0644, WALK_CACHED, EAGAIN, "O_CREAT NULL path") == 0);
    FIXTURE_CHECK(openat2_expect_err(-1, NULL, O_TRUNC | O_RDWR, 0, WALK_CACHED, EAGAIN, "O_TRUNC bad dfd NULL path") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, NULL, O_TMPFILE | O_RDWR, 0600, WALK_CACHED, EAGAIN, "O_TMPFILE NULL path") == 0);

    /* Non-mutating RESOLVE_CACHED checks path EFAULT, empty ENOENT, bad dirfd EBADF. */
    FIXTURE_CHECK(openat2_expect_err(base, NULL, O_RDONLY, 0, WALK_CACHED, EFAULT, "NULL path") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "", O_RDONLY, 0, WALK_CACHED, ENOENT, "empty path") == 0);
    FIXTURE_CHECK(openat2_expect_err(-1, "file", O_RDONLY, 0, WALK_CACHED, EBADF, "bad dirfd rel") == 0);

    /* Invalid open_how combinations return EINVAL before RESOLVE_CACHED EAGAIN. */
    FIXTURE_CHECK(openat2_expect_err(base, "file", O_CREAT | O_DIRECTORY | O_RDONLY, 0644, WALK_CACHED, EINVAL, "O_CREAT|O_DIRECTORY") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "file", O_PATH | O_CREAT, 0644, WALK_CACHED, EINVAL, "O_PATH|O_CREAT") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "file", O_PATH | O_TRUNC, 0, WALK_CACHED, EINVAL, "O_PATH|O_TRUNC") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "sub", O_TMPFILE | O_RDONLY, 0644, WALK_CACHED, EINVAL, "O_TMPFILE|O_RDONLY") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "sub", O_DIRECTORY | O_RDONLY, 0644, WALK_CACHED, EINVAL, "O_DIRECTORY with mode!=0") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "file", O_CREAT | O_RDONLY, 0644, WALK_CACHED | WALK_BENEATH | WALK_IN_ROOT, EINVAL, "BENEATH|IN_ROOT") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "file", O_CREAT | O_RDONLY, 0x10000, WALK_CACHED, EINVAL, "invalid mode bits") == 0);
    FIXTURE_CHECK(openat2_expect_err(base, "file", O_CREAT | O_RDONLY, 0644, WALK_CACHED | 0x8000, EINVAL, "unknown resolve bit") == 0);

    printf("INFO: openat2 RESOLVE_CACHED cache hits, misses, and error priorities verified\n");
    failed = 0;
cleanup:
    fixture_release(close_owned(&fd), "close openat2 cached probe fd", &failed);
    fixture_release(close_owned(&procfd), "close proc fd directory", &failed);
    fixture_release(close_owned(&sock_fd), "close openat2 cached unix socket", &failed);
    if (sock_bound) fixture_release(unlinkat(base, "sock", 0), "remove openat2 cached socket", &failed);
    if (loop_b_created) fixture_release(unlinkat(base, "loop_b", 0), "remove openat2 loop_b", &failed);
    if (loop_a_created) fixture_release(unlinkat(base, "loop_a", 0), "remove openat2 loop_a", &failed);
    if (sym_dangle_created) fixture_release(unlinkat(base, "sym_dangle", 0), "remove openat2 sym_dangle", &failed);
    if (sym_dir_created) fixture_release(unlinkat(base, "sym_dir", 0), "remove openat2 sym_dir", &failed);
    if (sym_file_created) fixture_release(unlinkat(base, "sym_file", 0), "remove openat2 sym_file", &failed);
    if (secret_created) fixture_release(unlinkat(base, "secret", 0), "remove openat2 secret", &failed);
    if (inner_created) fixture_release(unlinkat(base, "sub/inner", 0), "remove openat2 sub/inner", &failed);
    if (file_created) fixture_release(unlinkat(base, "file", 0), "remove openat2 file", &failed);
    if (sub_created) fixture_release(unlinkat(base, "sub", AT_REMOVEDIR), "remove openat2 sub", &failed);
    fixture_release(close_owned(&base), "close openat2 cached base dir", &failed);
    if (created) fixture_release(rmdir(tmp), "remove openat2 cached workspace", &failed);
    return failed;
}

int main(void)
{
    TEST_START("test-proc-root-cwd");
    char buf[PATH_MAX];
    char cwd[PATH_MAX];

    if (assert_symlink("/proc/self/root") < 0) return 1;
    printf("INFO: /proc/self/root is a symlink\n");

    if (readlink_to("/proc/self/root", buf, sizeof(buf)) < 0) return 1;
    if (strcmp(buf, "/") != 0) {
        fprintf(stderr, "FAIL: /proc/self/root -> '%s' (expected '/')\n", buf);
        return 1;
    }
    printf("INFO: /proc/self/root -> /\n");

    if (assert_symlink("/proc/self/cwd") < 0) return 1;
    printf("INFO: /proc/self/cwd is a symlink\n");

    if (getcwd(cwd, sizeof(cwd)) == NULL) {
        perror("FAIL: getcwd");
        return 1;
    }
    if (readlink_to("/proc/self/cwd", buf, sizeof(buf)) < 0) return 1;
    if (strcmp(buf, cwd) != 0) {
        fprintf(stderr, "FAIL: /proc/self/cwd -> '%s' (getcwd='%s')\n", buf, cwd);
        return 1;
    }
    printf("INFO: /proc/self/cwd -> %s (matches getcwd)\n", buf);

    if (chdir("/tmp") != 0) {
        fprintf(stderr, "FAIL: chdir(/tmp): %s\n", strerror(errno));
        return 1;
    }
    if (getcwd(cwd, sizeof(cwd)) == NULL) {
        perror("FAIL: getcwd after chdir");
        return 1;
    }
    if (readlink_to("/proc/self/cwd", buf, sizeof(buf)) < 0) return 1;
    if (strcmp(buf, "/tmp") != 0) {
        fprintf(stderr, "FAIL: after chdir, /proc/self/cwd -> '%s' (expected '/tmp')\n", buf);
        return 1;
    }
    printf("INFO: after chdir, /proc/self/cwd -> /tmp\n");

    if (readlink_to("/proc/self/root", buf, sizeof(buf)) < 0) return 1;
    if (strcmp(buf, "/") != 0) {
        fprintf(stderr, "FAIL: /proc/self/root changed after chdir: '%s'\n", buf);
        return 1;
    }

    if (chdir("/") != 0) {
        fprintf(stderr, "FAIL: chdir(/): %s\n", strerror(errno));
        return 1;
    }
    if (readlink_to("/proc/self/cwd", buf, sizeof(buf)) < 0) return 1;
    if (strcmp(buf, "/") != 0) {
        fprintf(stderr, "FAIL: after chdir(/), /proc/self/cwd -> '%s' (expected '/')\n", buf);
        return 1;
    }
    printf("INFO: after chdir(/), /proc/self/cwd -> /\n");

    if (test_fchdir() != 0)
        return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : STARRY_TEST_STATUS_FAIL;
    if (check_magic_target_identity() || check_proc_continuation())
        return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : STARRY_TEST_STATUS_FAIL;
    int failed = check_hardlink_path_identity();
    failed |= check_magic_pipe();
    failed |= check_proc_links_and_permissions();
    failed |= check_live_proc_inodes();
    failed |= check_openat2_resolve_cached();
    printf("INFO: checking AF_UNIX magic-link paths\n");
    failed |= check_unix_magic_paths();
    if (failed || __cleanup_failure)
        return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : STARRY_TEST_STATUS_FAIL;
    failed = test_chroot_cwd();
    if (failed || __cleanup_failure)
        return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : STARRY_TEST_STATUS_FAIL;
    printf("TEST_PROC_ROOT_CWD_PASSED\n");
    return 0;
}
