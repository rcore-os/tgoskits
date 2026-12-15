#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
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
    int recreated = 0;

    snprintf(del_dir, sizeof(del_dir), "%s/deleted-dir", base_dir);
    snprintf(expected, sizeof(expected), "%s (deleted)", del_dir);

    if (mkdir(del_dir, 0755) != 0) {
        perror("FAIL: mkdir deleted-dir");
        return 1;
    }
    del_fd = open(del_dir, O_RDONLY | O_DIRECTORY);
    if (del_fd < 0) {
        perror("FAIL: open deleted-dir");
        rmdir(del_dir);
        return 1;
    }
    if (rmdir(del_dir) != 0) {
        perror("FAIL: rmdir deleted-dir while fd open");
        failed = 1;
        goto cleanup;
    }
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
    recreated = 1;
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
    if (chdir(base_dir) != 0) {
        perror("FAIL: restore cwd after deleted-dir fchdir test");
        failed = 1;
    }
    if (del_fd >= 0) close(del_fd);
    if (recreated) rmdir(del_dir);
    return failed;
}

static int test_fchdir_unprivileged_eacces(const char *nox_path, const char *expected_cwd)
{
    if (geteuid() == 0) {
        if (setgid(65534) != 0 || setuid(65534) != 0) {
            perror("FAIL: drop privileges for fchdir EACCES check");
            return 1;
        }
    }

    int fd = open(nox_path, O_RDONLY | O_DIRECTORY);
    if (fd < 0) {
        perror("FAIL: open non-executable dir O_RDONLY|O_DIRECTORY");
        return 1;
    }
    errno = 0;
    long ret = syscall(SYS_fchdir, fd);
    int saved_errno = errno;
    close(fd);
    if (ret != -1 || saved_errno != EACCES) {
        fprintf(stderr, "FAIL: fchdir(0444 dir) returned %ld errno=%d (expected -1 EACCES)\n",
                ret, saved_errno);
        return 1;
    }

    int path_fd = open(nox_path, O_PATH | O_DIRECTORY);
    if (path_fd < 0) {
        perror("FAIL: open non-executable dir O_PATH|O_DIRECTORY");
        return 1;
    }
    errno = 0;
    ret = syscall(SYS_fchdir, path_fd);
    saved_errno = errno;
    close(path_fd);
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
    char base[] = "/tmp/starry-fchdir-XXXXXX";
    if (mkdtemp(base) == NULL) {
        perror("FAIL: mkdtemp for fchdir");
        return 1;
    }

    int failed = 0;
    int reg_fd = -1;
    int reg_path_fd = -1;
    int sub_fd = -1;
    int base_path_fd = -1;
    char sub[PATH_MAX];
    char nox[PATH_MAX];
    char reg[PATH_MAX];

    snprintf(sub, sizeof(sub), "%s/sub", base);
    snprintf(nox, sizeof(nox), "%s/nox", base);
    snprintf(reg, sizeof(reg), "%s/reg", base);

    if (chmod(base, 0755) != 0 || mkdir(sub, 0755) != 0 || mkdir(nox, 0444) != 0
        || chmod(nox, 0444) != 0) {
        perror("FAIL: prepare fchdir test directories");
        failed = 1;
        goto cleanup;
    }
    reg_fd = open(reg, O_CREAT | O_RDWR, 0644);
    if (reg_fd < 0) {
        perror("FAIL: create fchdir test file");
        failed = 1;
        goto cleanup;
    }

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

    fflush(NULL);
    child = fork();
    if (child == 0) {
        _exit(test_fchdir_unprivileged_eacces(nox, base));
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
    if (reg_fd >= 0) close(reg_fd);
    if (reg_path_fd >= 0) close(reg_path_fd);
    if (sub_fd >= 0) close(sub_fd);
    if (base_path_fd >= 0) close(base_path_fd);
    if (chdir("/") != 0) {
        perror("FAIL: restore cwd to / after fchdir tests");
        failed = 1;
    }
    unlink(reg);
    chmod(nox, 0755);
    rmdir(nox);
    rmdir(sub);
    rmdir(base);
    return failed;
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

    if (test_fchdir() != 0) return 1;
    if (test_chroot_cwd() != 0) return 1;
    printf("TEST_PROC_ROOT_CWD_PASSED\n");
    return 0;
}
