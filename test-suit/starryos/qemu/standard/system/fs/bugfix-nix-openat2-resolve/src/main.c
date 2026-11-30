/* Regression for the openat2 contract used by Nix NAR restoration. */
#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define RESOLVE_NO_SYMLINKS 0x04
#define RESOLVE_BENEATH 0x08

#ifndef SYS_openat2
#if defined(__x86_64__) || defined(__aarch64__) || defined(__riscv) ||         \
    defined(__loongarch64)
#define SYS_openat2 437
#else
#error "SYS_openat2 is unknown for this architecture"
#endif
#endif

struct open_how {
    uint64_t flags;
    uint64_t mode;
    uint64_t resolve;
};

static int failures;

#define CHECK(condition, message)                                            \
    do {                                                                     \
        if (condition) {                                                     \
            printf("PASS: %s\n", message);                                  \
        } else {                                                             \
            printf("FAIL: %s: errno=%d (%s)\n", message, errno,              \
                   strerror(errno));                                         \
            failures++;                                                      \
        }                                                                    \
    } while (0)

static int openat2_beneath_no_symlinks(int dirfd, const char *path,
                                       uint64_t flags, uint64_t mode)
{
    const struct open_how how = {
        .flags = flags,
        .mode = mode,
        .resolve = RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS,
    };

    return (int)syscall(SYS_openat2, dirfd, path, &how, sizeof(how));
}

static void check_parent_at_boundary(int rootfd)
{
    CHECK(mkdirat(rootfd, "private", 0700) == 0, "create an unsearchable parent");
    CHECK(mkdirat(rootfd, "private/boundary", 0755) == 0, "create a dirfd boundary");
    CHECK(mkdirat(rootfd, "private/boundary/child", 0755) == 0, "create a searchable child");
    int boundary = openat(rootfd, "private/boundary", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(boundary >= 0, "open dirfd before changing credentials");
    if (boundary >= 0) {
        pid_t pid = fork();
        if (pid == 0) {
            if (setuid(65534) != 0) {
                _exit(1);
            }
            int fd = openat2_beneath_no_symlinks(boundary, "child/..",
                                                O_RDONLY | O_DIRECTORY, 0);
            struct stat expected, actual;
            _exit(fd < 0 || fstat(boundary, &expected) != 0 || fstat(fd, &actual) != 0 ||
                  expected.st_dev != actual.st_dev || expected.st_ino != actual.st_ino);
        }
        int status;
        CHECK(pid > 0 && waitpid(pid, &status, 0) == pid &&
                  WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "child/.. opens the dirfd without searching its actual parent");
        close(boundary);
    }
    unlinkat(rootfd, "private/boundary/child", AT_REMOVEDIR);
    unlinkat(rootfd, "private/boundary", AT_REMOVEDIR);
    unlinkat(rootfd, "private", AT_REMOVEDIR);
}

static void check_symlink_budget(int rootfd)
{
    char link[32], target[32];
    for (int i = 1; i <= 20; ++i) {
        snprintf(link, sizeof link, "via%d", i);
        snprintf(target, sizeof target, "via%d", i + 1);
        CHECK(symlinkat(i == 20 ? "sub" : target, rootfd, link) == 0,
              "create an intermediate symlink");
        snprintf(link, sizeof link, "sub/leaf%d", i);
        snprintf(target, sizeof target, "leaf%d", i + 1);
        CHECK(symlinkat(i == 20 ? "config.guess" : target, rootfd, link) == 0,
              "create a final symlink");
    }
    int fd = openat(rootfd, "via1/leaf1", O_RDONLY | O_CLOEXEC);
    CHECK(fd >= 0, "a path may follow forty symlinks");
    if (fd >= 0) {
        close(fd);
    }
    CHECK(unlinkat(rootfd, "sub/leaf20", 0) == 0 &&
              symlinkat("leaf21", rootfd, "sub/leaf20") == 0 &&
              symlinkat("config.guess", rootfd, "sub/leaf21") == 0,
          "add a forty-first symlink");
    errno = 0;
    fd = openat(rootfd, "via1/leaf1", O_RDONLY | O_CLOEXEC);
    CHECK(fd == -1 && errno == ELOOP, "parent and final traversals share one symlink budget");
    if (fd >= 0) {
        close(fd);
    }
    for (int i = 1; i <= 21; ++i) {
        snprintf(link, sizeof link, "sub/leaf%d", i);
        unlinkat(rootfd, link, 0);
        if (i <= 20) {
            snprintf(link, sizeof link, "via%d", i);
            unlinkat(rootfd, link, 0);
        }
    }
}

int main(void)
{
    const char *root = "/tmp/nix-openat2-resolve";
    char created[128];
    char link_path[128];

    snprintf(created, sizeof(created), "%s/sub/config.guess", root);
    snprintf(link_path, sizeof(link_path), "%s/link", root);
    unlink(created);
    unlink(link_path);
    rmdir("/tmp/nix-openat2-resolve/sub");
    rmdir(root);

    CHECK(mkdir(root, 0700) == 0, "create fixture root");
    CHECK(mkdir("/tmp/nix-openat2-resolve/sub", 0700) == 0,
          "create fixture subdirectory");

    int rootfd = open(root, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(rootfd >= 0, "open fixture root directory");
    if (rootfd < 0)
        return 1;

    int filesystem_rootfd = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(filesystem_rootfd >= 0, "open filesystem root directory");
    if (filesystem_rootfd >= 0) {
        int dotfd = openat2_beneath_no_symlinks(
            filesystem_rootfd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC, 0);
        CHECK(dotfd >= 0, "RESOLVE_BENEATH opens root directory dot path");
        if (dotfd >= 0)
            close(dotfd);
        close(filesystem_rootfd);
    }

    int fd = openat2_beneath_no_symlinks(
        rootfd, "sub/config.guess", O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC,
        0666);
    CHECK(fd >= 0,
          "Nix openat2 RESOLVE_BENEATH|RESOLVE_NO_SYMLINKS file creation");
    if (fd >= 0) {
        CHECK(write(fd, "nix\n", 4) == 4, "write restored NAR file");
        close(fd);
    }
    check_parent_at_boundary(rootfd);
    check_symlink_budget(rootfd);

    errno = 0;
    fd = openat2_beneath_no_symlinks(
        rootfd, "../nix-openat2-escape",
        O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0666);
    CHECK(fd == -1 && (errno == EXDEV || errno == ELOOP),
          "RESOLVE_BENEATH rejects parent escape");
    if (fd >= 0) {
        close(fd);
        unlink("/tmp/nix-openat2-escape");
    }

    CHECK(symlink("sub", link_path) == 0, "create fixture symlink");
    errno = 0;
    fd = openat2_beneath_no_symlinks(
        rootfd, "link/via-symlink", O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC,
        0666);
    CHECK(fd == -1 && errno == ELOOP,
          "RESOLVE_NO_SYMLINKS rejects an intermediate symlink");
    if (fd >= 0) {
        close(fd);
        unlink("/tmp/nix-openat2-resolve/sub/via-symlink");
    }

    errno = 0;
    fd = openat2_beneath_no_symlinks(rootfd, "link", O_RDONLY | O_CLOEXEC, 0);
    CHECK(fd == -1 && errno == ELOOP,
          "RESOLVE_NO_SYMLINKS rejects a final symlink");
    if (fd >= 0)
        close(fd);

    errno = 0;
    fd = openat2_beneath_no_symlinks(
        rootfd, "link", O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0666);
    CHECK(fd == -1 && errno == EEXIST,
          "O_CREAT|O_EXCL reports an existing final symlink without following it");
    if (fd >= 0)
        close(fd);
    fd = openat2_beneath_no_symlinks(rootfd, "link", O_PATH | O_NOFOLLOW | O_CLOEXEC, 0);
    struct stat link_stat;
    CHECK(fd >= 0 && fstat(fd, &link_stat) == 0 && S_ISLNK(link_stat.st_mode),
          "O_PATH|O_NOFOLLOW can obtain a handle to the final symlink");
    if (fd >= 0)
        close(fd);

    close(rootfd);
    unlink(created);
    unlink(link_path);
    rmdir("/tmp/nix-openat2-resolve/sub");
    rmdir(root);

    if (failures != 0) {
        printf("NIX_OPENAT2_RESOLVE_FAILED: %d failure(s)\n", failures);
        return 1;
    }
    puts("NIX_OPENAT2_RESOLVE_PASSED");
    return 0;
}
