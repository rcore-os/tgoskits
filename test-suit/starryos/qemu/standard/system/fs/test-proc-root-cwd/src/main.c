#define _GNU_SOURCE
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
    int dot = syscall(SYS_openat, AT_FDCWD, ".", O_PATH | O_DIRECTORY, 0);
    int parent = syscall(SYS_openat, AT_FDCWD, "..", O_PATH | O_DIRECTORY, 0);
    int failed = expect_same_directory(dot, parent, "openat(..)");
    if (parent >= 0) {
        errno = 0;
        int marker = syscall(SYS_openat, parent, outside_marker, O_RDONLY, 0);
        if (marker >= 0 || errno != ENOENT) {
            fprintf(stderr, "FAIL: root-external marker reachable, fd=%d errno=%d\n",
                    marker, errno);
            failed = 1;
        }
        if (marker >= 0) close(marker);
        close(parent);
    }
    struct raw_open_how how = {.flags = O_PATH | O_DIRECTORY};
    parent = syscall(SYS_openat2, AT_FDCWD, "../..", &how, sizeof(how));
    failed |= expect_same_directory(dot, parent, "openat2(../..)");
    if (parent >= 0) close(parent);
#ifdef SYS_open
    parent = syscall(SYS_open, "..", O_PATH | O_DIRECTORY, 0);
    failed |= expect_same_directory(dot, parent, "open(..)");
    if (parent >= 0) close(parent);
#endif
    /* A dirfd is a permission starting point, not a containment root. */
    if (mkdir("child", 0700) != 0) {
        perror("FAIL: create child directory");
        if (dot >= 0) close(dot);
        return 1;
    }
    int child = syscall(SYS_openat, AT_FDCWD, "child", O_PATH | O_DIRECTORY, 0);
    parent = syscall(SYS_openat, child, "..", O_PATH | O_DIRECTORY, 0);
    failed |= expect_same_directory(dot, parent, "openat(child, ..)");
    if (parent >= 0) close(parent);
    if (child >= 0) close(child);
    if (syscall(SYS_chdir, "../..") != 0) {
        perror("FAIL: chdir(../..)");
        failed = 1;
    }
    parent = syscall(SYS_openat, AT_FDCWD, ".", O_PATH | O_DIRECTORY, 0);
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
    int mounted = 0;
    int failed = 0;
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
        failed = child < 0 || waitpid(child, &status, 0) != child
                 || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
    } else {
        failed = 1;
    }
cleanup:
    if (fchdir(outside) != 0) {
        perror("FAIL: restore outside cwd for cleanup");
        return 1;
    }
    for (; mounted > 0; --mounted) {
        if (umount(relative_root) != 0) {
            perror("FAIL: detach covering mount");
            failed = 1;
        }
    }
    return failed;
}

static int check_chroot_cwd(const char *root, const char *outside_marker)
{
    int outside = open("/", O_RDONLY | O_DIRECTORY);
    if (outside < 0 || syscall(SYS_chroot, root) != 0 || chdir("/") != 0) {
        perror("FAIL: prepare chroot cwd");
        return 1;
    }
    if (expect_raw_cwd("/") != 0) return 1;
    if (chdir("/nested") != 0) {
        perror("FAIL: chdir nested");
        return 1;
    }
    if (expect_raw_cwd("/nested") != 0) return 1;
    /* An open directory can remain outside the new process root. Test the raw
     * syscall because libc may reject Linux's non-absolute unreachable path. */
    if (fchdir(outside) != 0) {
        perror("FAIL: restore outside cwd");
        return 1;
    }
    if (expect_raw_cwd("(unreachable)/") != 0) return 1;
    int failed = check_covered_root_cwd(root, outside, outside_marker, 1);
    if (!failed) failed = check_covered_root_cwd(root, outside, outside_marker, 2);
    if (close(outside) != 0) {
        perror("FAIL: close outside directory");
        return 1;
    }
    if (failed) return 1;
    printf("INFO: raw getcwd respects the process root and unreachable cwd\n");
    return 0;
}

static int test_chroot_cwd(void)
{
    char root[] = "/tmp/starry-root-cwd-XXXXXX";
    if (mkdtemp(root) == NULL) {
        perror("FAIL: mkdtemp");
        return 1;
    }
    char nested[sizeof(root) + sizeof("/nested")];
    snprintf(nested, sizeof(nested), "%s/nested", root);
    if (mkdir(nested, 0700) != 0) {
        perror("FAIL: mkdir nested");
        rmdir(root);
        return 1;
    }
    char marker[] = "/tmp/starry-root-outside-XXXXXX";
    int failed = 0;
    int marker_fd = mkstemp(marker);
    if (marker_fd < 0) {
        perror("FAIL: create outside marker");
        failed = 1;
        goto cleanup_directories;
    }
    if (close(marker_fd) != 0) {
        perror("FAIL: close outside marker");
        failed = 1;
        goto cleanup_marker;
    }
    fflush(NULL);
    pid_t child = fork();
    if (child == 0) exit(check_chroot_cwd(root, strrchr(marker, '/') + 1));
    int status = 0;
    failed = child < 0 || waitpid(child, &status, 0) != child;
    if (failed) perror("FAIL: chroot child");
    failed = failed || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
cleanup_marker:
    if (unlink(marker) != 0) {
        perror("FAIL: clean outside marker");
        failed = 1;
    }
cleanup_directories:
    if (rmdir(nested) != 0) {
        perror("FAIL: clean nested directory");
        failed = 1;
    }
    if (rmdir(root) != 0) {
        perror("FAIL: clean chroot directory");
        failed = 1;
    }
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
    char thread[128], path[128], wanted[128];
    long tid = syscall(SYS_gettid);
    snprintf(wanted, sizeof(wanted), "%d/task/%ld", getpid(), tid);
    snprintf(path, sizeof(path), "/proc/%ld/status", tid);
    int fd = syscall(SYS_openat, AT_FDCWD, path, O_RDONLY, 0);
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
        int dir = syscall(SYS_openat, AT_FDCWD, "/proc/self/fd", O_RDONLY | O_DIRECTORY, 0);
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

static int check_magic_target_identity(void)
{
    char tmp[] = "/tmp/proc-magic-XXXXXX";
    MAGIC_CHECK(mkdtemp(tmp) != NULL);
    int base = open(tmp, O_RDONLY | O_DIRECTORY);
    MAGIC_CHECK(base >= 0 && mkdirat(base, "old", 0700) == 0);
    int held = openat(base, "old", O_RDONLY | O_DIRECTORY);
    MAGIC_CHECK(held >= 0);
    int contents = openat(held, "probe", O_RDWR | O_CREAT | O_EXCL, 0600);
    MAGIC_CHECK(contents >= 0 && write(contents, "live", 4) == 4);
    MAGIC_CHECK(renameat(base, "old", base, "new") == 0);
    /* A lookup that repeats the path string must not accidentally succeed. */
    MAGIC_CHECK(mkdirat(base, "old", 0700) == 0);
    char fdlink[128], nested[160], text[PATH_MAX];
    snprintf(fdlink, sizeof(fdlink), "/proc/self/fd/%d", held);
    snprintf(nested, sizeof(nested), "%s/probe", fdlink);
    int reopened = syscall(SYS_openat, AT_FDCWD, nested, O_RDONLY, 0);
    MAGIC_CHECK(reopened >= 0);
    char data[8] = {0};
    MAGIC_CHECK(read(reopened, data, 4) == 4 && !memcmp(data, "live", 4));
    struct stat st, expected;
    MAGIC_CHECK(fstat(contents, &expected) == 0 && fstatat(AT_FDCWD, nested, &st, 0) == 0);
    MAGIC_CHECK(st.st_ino == expected.st_ino && st.st_dev == expected.st_dev);
#ifdef SYS_statx
    /* The minimal sysroot does not ship the statx UAPI header. */
    struct { uint64_t prefix[4]; uint64_t inode; uint64_t rest[27]; } stx;
    MAGIC_CHECK(syscall(SYS_statx, AT_FDCWD, nested, 0, 0x100 /* STATX_INO */, &stx) == 0);
    MAGIC_CHECK(stx.inode == expected.st_ino);
#endif
    MAGIC_CHECK(readlink_to(fdlink, text, sizeof(text)) == 0 && strstr(text, "/new") != NULL);
    MAGIC_CHECK(symlinkat("probe", held, "relative") == 0);
    snprintf(nested, sizeof(nested), "%s/relative", fdlink);
    MAGIC_CHECK(readlink_to(nested, text, sizeof(text)) == 0 && !strcmp(text, "probe"));
    MAGIC_CHECK(syscall(SYS_chdir, fdlink) == 0);
    MAGIC_CHECK(syscall(SYS_chdir, "/proc/self/cwd") == 0);
    char newpath[PATH_MAX];
    snprintf(newpath, sizeof(newpath), "%s/new", tmp);
    MAGIC_CHECK(expect_raw_cwd(newpath) == 0 && syscall(SYS_chdir, "/") == 0);
#ifdef SYS_open_tree
    int tree = syscall(SYS_open_tree, AT_FDCWD, fdlink, 0);
    MAGIC_CHECK(expect_same_directory(held, tree, "open_tree(procfd)") == 0);
    close(tree);
#endif
    int procfd = open("/proc/self/fd", O_RDONLY | O_DIRECTORY);
    MAGIC_CHECK(procfd >= 0);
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
            return 1;
        }
    }
    struct raw_open_how how = {.flags = O_RDONLY, .resolve = WALK_IN_ROOT | WALK_NO_MAGICLINKS};
    int scoped = syscall(SYS_openat2, held, "/../probe", &how, sizeof(how));
    MAGIC_CHECK(scoped >= 0);
    close(scoped);

    const int access[] = { O_RDONLY, O_WRONLY, O_RDWR, O_PATH };
    const mode_t permissions[] = { 0500, 0300, 0700, 0000 };
    for (size_t i = 0; i < sizeof(access) / sizeof(access[0]); ++i) {
        int fd = openat(held, "probe", access[i]);
        MAGIC_CHECK(fd >= 0);
        snprintf(nested, sizeof(nested), "%d", fd);
        MAGIC_CHECK(fstatat(procfd, nested, &st, AT_SYMLINK_NOFOLLOW) == 0);
        MAGIC_CHECK(S_ISLNK(st.st_mode) && (st.st_mode & 0777) == permissions[i] && st.st_size == 64);
        close(fd);
    }

    snprintf(fdlink, sizeof(fdlink), "/proc/self/fd/%d", contents);
    MAGIC_CHECK(renameat(held, "probe", held, "removed") == 0);
    MAGIC_CHECK(unlinkat(held, "removed", 0) == 0);
    MAGIC_CHECK(readlink_to(fdlink, text, sizeof(text)) == 0 && strstr(text, " (deleted)") != NULL);
    int deleted = syscall(SYS_openat, AT_FDCWD, fdlink, O_RDONLY, 0);
    MAGIC_CHECK(deleted >= 0 && read(deleted, data, 4) == 4 && !memcmp(data, "live", 4));
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, fdlink, O_RDONLY | O_NOFOLLOW, 0) == -1 && errno == ELOOP);
    int linkfd = syscall(SYS_openat, AT_FDCWD, fdlink, O_PATH | O_NOFOLLOW, 0);
    MAGIC_CHECK(linkfd >= 0 && fstat(linkfd, &st) == 0 && S_ISLNK(st.st_mode));
#ifdef SYS_open_tree
    int tree_link = syscall(SYS_open_tree, AT_FDCWD, fdlink, AT_SYMLINK_NOFOLLOW);
    MAGIC_CHECK(tree_link >= 0 && fstat(tree_link, &st) == 0 && S_ISLNK(st.st_mode));
    close(tree_link);
#endif
    how.flags = O_PATH | O_NOFOLLOW;
    how.resolve = WALK_NO_MAGICLINKS | WALK_NO_SYMLINKS;
    int restricted_link = syscall(SYS_openat2, procfd, strrchr(fdlink, '/') + 1, &how, sizeof(how));
    MAGIC_CHECK(restricted_link >= 0 && fstat(restricted_link, &st) == 0 && S_ISLNK(st.st_mode));
    close(restricted_link);
    /* musl substitutes a one-byte buffer for zero-length readlinkat. */
    MAGIC_CHECK(syscall(SYS_readlinkat, linkfd, "", text, 0) == -1 && errno == EINVAL);
    ssize_t linklen = syscall(SYS_readlinkat, linkfd, "", text, sizeof(text) - 1);
    MAGIC_CHECK(linklen > 0);
    text[linklen] = '\0';
    if (!strstr(text, "/new/removed (deleted)")) {
        fprintf(stderr, "FAIL: readlinkat after rename and unlink: %s\n", text);
        return 1;
    }
    MAGIC_CHECK(syscall(SYS_readlinkat, deleted, "", text, sizeof(text)) == -1 && errno == ENOENT);
    snprintf(nested, sizeof(nested), "%s/", fdlink);
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, nested, O_PATH, 0) == -1 && errno == ENOTDIR);

    MAGIC_CHECK(readlink_to("/proc/self/ns/mnt", text, sizeof(text)) == 0 && !strncmp(text, "mnt:[", 5));
    MAGIC_CHECK(lstat("/proc/self/ns/mnt", &st) == 0 && S_ISLNK(st.st_mode) && (st.st_mode & 0777) == 0777);
    int ns_link = syscall(SYS_openat, AT_FDCWD, "/proc/self/ns/mnt", O_PATH | O_NOFOLLOW, 0);
    int ns_path = syscall(SYS_openat, AT_FDCWD, "/proc/self/ns/mnt", O_PATH, 0);
    int ns = syscall(SYS_openat, AT_FDCWD, "/proc/self/ns/mnt", O_RDONLY, 0);
    MAGIC_CHECK(ns_link >= 0 && ns_path >= 0 && ns >= 0);
    MAGIC_CHECK(syscall(SYS_setns, ns_link, 0) == -1 && errno == EBADF);
    MAGIC_CHECK(syscall(SYS_setns, ns_path, 0) == -1 && errno == EBADF);
    MAGIC_CHECK(read(ns_path, data, sizeof(data)) == -1 && errno == EBADF);
    MAGIC_CHECK(syscall(SYS_setns, ns, 0) == 0);
    snprintf(nested, sizeof(nested), "/proc/self/fd/%d", ns_path);
    MAGIC_CHECK(readlink_to(nested, text, sizeof(text)) == 0 && !strncmp(text, "mnt:[", 5));
    int reopened_ns = syscall(SYS_openat, AT_FDCWD, nested, O_RDONLY, 0);
    MAGIC_CHECK(reopened_ns >= 0 && syscall(SYS_setns, reopened_ns, 0) == 0);
    close(reopened_ns);
    MAGIC_CHECK(syscall(SYS_openat, AT_FDCWD, "/proc/self/ns/mnt/foo", O_PATH, 0) == -1 && errno == ENOTDIR);

    close(ns); close(ns_path); close(ns_link); close(linkfd); close(deleted);
    close(procfd); close(reopened); close(contents);
    MAGIC_CHECK(unlinkat(held, "relative", 0) == 0);
    close(held);
    MAGIC_CHECK(unlinkat(base, "old", AT_REMOVEDIR) == 0 && unlinkat(base, "new", AT_REMOVEDIR) == 0);
    close(base);
    MAGIC_CHECK(rmdir(tmp) == 0);
    return 0;
}

static int check_hardlink_path_identity(void)
{
    char path[] = "/tmp/proc-hardlink-XXXXXX";
    int fd = mkstemp(path);
    char alias[sizeof(path) + 2], fdlink[64], link[PATH_MAX];
    snprintf(alias, sizeof(alias), "%s-b", path);
    snprintf(fdlink, sizeof(fdlink), "/proc/self/fd/%d", fd);
    MAGIC_CHECK(fd >= 0 && linkat(AT_FDCWD, path, AT_FDCWD, alias, 0) == 0);
    MAGIC_CHECK(renameat(AT_FDCWD, path, AT_FDCWD, alias) == 0);
    struct stat a, b;
    MAGIC_CHECK(stat(path, &a) == 0 && stat(alias, &b) == 0 && a.st_ino == b.st_ino);
    MAGIC_CHECK(readlink_to(fdlink, link, sizeof(link)) == 0 && !strcmp(link, path));
    int alias_fd = open(alias, O_RDONLY);
    MAGIC_CHECK(alias_fd >= 0);
    char alias_fdlink[64];
    snprintf(alias_fdlink, sizeof(alias_fdlink), "/proc/self/fd/%d", alias_fd);
    MAGIC_CHECK(readlink_to(alias_fdlink, link, sizeof(link)) == 0 && !strcmp(link, alias));

    /* Names of hard links are independent even when the inode stays live. */
    MAGIC_CHECK(unlink(path) == 0);
    MAGIC_CHECK(linkat(AT_FDCWD, alias, AT_FDCWD, path, 0) == 0);
    char deleted[sizeof(path) + sizeof(" (deleted)")];
    snprintf(deleted, sizeof(deleted), "%s (deleted)", path);
    MAGIC_CHECK(readlink_to(fdlink, link, sizeof(link)) == 0 && !strcmp(link, deleted));
    MAGIC_CHECK(readlink_to(alias_fdlink, link, sizeof(link)) == 0 && !strcmp(link, alias));
    MAGIC_CHECK(fstat(fd, &a) == 0 && stat(path, &b) == 0 && a.st_ino == b.st_ino);
    MAGIC_CHECK(close(alias_fd) == 0 && close(fd) == 0);
    MAGIC_CHECK(unlink(alias) == 0 && unlink(path) == 0);
    return 0;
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
        int r = syscall(SYS_openat, AT_FDCWD, devfd, O_RDONLY, 0);
        if (r < 0) _exit(11);
        size_t total = 0;
        while (total < 2) {
            ssize_t n = read(r, buf + total, 2 - total);
            if (n <= 0) _exit(12);
            total += (size_t)n;
        }
        if (memcmp(buf, "ab", 2) != 0) _exit(13);
        if (read(r, &byte, 1) != 0) _exit(14);
        int r2 = syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY, 0);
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
    int r_nb = syscall(SYS_openat, AT_FDCWD, devfd, O_RDONLY | O_NONBLOCK, 0);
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
    int w_nb = syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY | O_NONBLOCK, 0);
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
        int w_blk = syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY, 0);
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
    int pathfd = syscall(SYS_openat, AT_FDCWD, procfd, O_PATH, 0);
    MAGIC_CHECK(pathfd >= 0);
    MAGIC_CHECK(close(ends[0]) == 0 && close(ends[1]) == 0);
    snprintf(pathlink, sizeof(pathlink), "/proc/self/fd/%d", pathfd);
    int w_only = syscall(SYS_openat, AT_FDCWD, pathlink, O_WRONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(w_only >= 0);
    int r_only = syscall(SYS_openat, AT_FDCWD, pathlink, O_RDONLY, 0);
    MAGIC_CHECK(r_only >= 0 && write(w_only, "k", 1) == 1 && read(r_only, &byte, 1) == 1 && byte == 'k');
    int rw_fd = syscall(SYS_openat, AT_FDCWD, pathlink, O_RDWR, 0);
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
    int w_revived = syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY | O_NONBLOCK, 0);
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
    int r_revived = syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_NONBLOCK, 0);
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
    int rw_nb = syscall(SYS_openat, AT_FDCWD, procfd, O_RDWR | O_NONBLOCK, 0);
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
    int r_after_rw = syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_NONBLOCK, 0);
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
    int w_cross = syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY | O_NONBLOCK, 0);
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
    int w_app = syscall(SYS_openat, AT_FDCWD, procfd, O_WRONLY | O_APPEND, 0);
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
    int r_trunc = syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_TRUNC, 0);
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
    int r_coe = syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY | O_CLOEXEC, 0);
    MAGIC_CHECK(r_coe >= 0 && fcntl(r_coe, F_GETFD) == FD_CLOEXEC && close(r_coe) == 0);
    int r_nocoe = syscall(SYS_openat, AT_FDCWD, procfd, O_RDONLY, 0);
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
    int fd = syscall(SYS_openat, AT_FDCWD, path, O_PATH, 0);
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
    int reader = syscall(SYS_openat, AT_FDCWD, path, O_RDONLY | O_NONBLOCK, 0);
    MAGIC_CHECK(reader >= 0 && write(ends[1], "x", 1) == 1);
    MAGIC_CHECK(read(reader, &byte, 1) == 1 && byte == 'x' && close(reader) == 0);
    int pathfd = syscall(SYS_openat, AT_FDCWD, path, O_PATH, 0);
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
    int linkfd = syscall(SYS_openat, AT_FDCWD, path, O_PATH | O_NOFOLLOW, 0);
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
    int event = syscall(SYS_eventfd2, 0, 0);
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
    char tmp[] = "/tmp/proc-unix-XXXXXX";
    MAGIC_CHECK(mkdtemp(tmp) != NULL);
    int cwd = open(".", O_RDONLY | O_DIRECTORY);
    int dir = open(tmp, O_RDONLY | O_DIRECTORY);
    MAGIC_CHECK(cwd >= 0 && dir >= 0 && fchdir(dir) == 0);
    struct sockaddr_un stream = {.sun_family = AF_UNIX, .sun_path = "/proc/self/cwd/stream"};
    struct sockaddr_un peer = {.sun_family = AF_UNIX};
    snprintf(peer.sun_path, sizeof(peer.sun_path), "/proc/self/fd/%d/stream", dir);
    int listener = socket(AF_UNIX, SOCK_STREAM, 0);
    int client = socket(AF_UNIX, SOCK_STREAM, 0);
    MAGIC_CHECK(listener >= 0 && client >= 0);
    mode_t mask = umask(0027);
    MAGIC_CHECK(bind(listener, (struct sockaddr *)&stream, sizeof(stream)) == 0);
    umask(mask);
    struct stat st;
    MAGIC_CHECK(stat("stream", &st) == 0 && S_ISSOCK(st.st_mode) &&
                (st.st_mode & 0777) == 0750 && st.st_uid == geteuid() && st.st_gid == getegid());
    MAGIC_CHECK(listen(listener, 1) == 0 && connect(client, (struct sockaddr *)&peer, sizeof(peer)) == 0);
    int accepted = accept4(listener, NULL, NULL, SOCK_NONBLOCK);
    char byte;
    MAGIC_CHECK(accepted >= 0 && write(client, "s", 1) == 1);
    MAGIC_CHECK(read(accepted, &byte, 1) == 1 && byte == 's');
    close(accepted);
    close(client);
    close(listener);
    MAGIC_CHECK(unlink("stream") == 0);

    struct sockaddr_un dgram = {.sun_family = AF_UNIX, .sun_path = "/proc/self/cwd/dgram"};
    snprintf(peer.sun_path, sizeof(peer.sun_path), "/proc/self/root%s/dgram", tmp);
    int receiver = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    int sender = socket(AF_UNIX, SOCK_DGRAM, 0);
    MAGIC_CHECK(receiver >= 0 && sender >= 0);
    MAGIC_CHECK(bind(receiver, (struct sockaddr *)&dgram, sizeof(dgram)) == 0);
    MAGIC_CHECK(sendto(sender, "d", 1, 0, (struct sockaddr *)&peer, sizeof(peer)) == 1);
    MAGIC_CHECK(recv(receiver, &byte, 1, 0) == 1 && byte == 'd');
    close(sender);
    close(receiver);
    MAGIC_CHECK(unlink("dgram") == 0 && fchdir(cwd) == 0 && rmdir(tmp) == 0);
    close(dir);
    close(cwd);
    return 0;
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

int main(void)
{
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

    if (check_magic_target_identity() || check_proc_continuation()) return 1;
    int failed = check_hardlink_path_identity();
    failed |= check_magic_pipe();
    failed |= check_proc_links_and_permissions();
    failed |= check_live_proc_inodes();
    printf("INFO: checking AF_UNIX magic-link paths\n");
    failed |= check_unix_magic_paths();
    if (failed) return 1;
    if (test_chroot_cwd() != 0) return 1;
    printf("TEST_PROC_ROOT_CWD_PASSED\n");
    return 0;
}
