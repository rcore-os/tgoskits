/*
 * Minimal dynamic confirmation for LTP-derived syscall conformance fixes.
 *
 * Scope is intentionally narrow:
 * - multi-component PATH_MAX handling for representative path syscalls
 */

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/inotify.h>
#include <sys/xattr.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef STATX_BASIC_STATS
#define STATX_BASIC_STATS 0x000007ffU
#endif

#ifndef PATH_MAX
#define PATH_MAX 4096
#endif

static int pass_count;
static int fail_count;

#define CHECK(cond, msg) do {                                           \
    if (cond) {                                                         \
        printf("  PASS | %s:%d | %s\n", __FILE__, __LINE__, msg);      \
        pass_count++;                                                   \
    } else {                                                            \
        printf("  FAIL | %s:%d | %s | errno=%d (%s)\n",                \
               __FILE__, __LINE__, msg, errno, strerror(errno));        \
        fail_count++;                                                   \
    }                                                                   \
} while (0)

static char *make_long_path(void)
{
    char *path = malloc(PATH_MAX + 1);
    size_t pos = 0;

    if (!path) {
        return NULL;
    }

    while (pos + 2 < PATH_MAX) {
        path[pos++] = 'a';
        path[pos++] = '/';
    }
    while (pos < PATH_MAX) {
        path[pos++] = 'b';
    }
    path[pos] = '\0';
    return path;
}

static void expect_path_errno(const char *name, int ret, int expected)
{
    if (ret >= 0) {
        close(ret);
    }
    CHECK(ret == -1 && errno == expected, name);
}

static void expect_ret_errno(const char *name, long ret, int expected)
{
    CHECK(ret == -1 && errno == expected, name);
}

struct test_file_handle {
    unsigned int handle_bytes;
    int handle_type;
    unsigned char f_handle[8];
};

static void test_pathmax_min(void)
{
    char *path = make_long_path();
    struct stat st;
    struct statfs sfs;
    int ifd;
#ifdef SYS_statx
    long statx_buf[64];
#endif

    printf("[TEST] PATH_MAX minimal conformance\n");
    CHECK(path != NULL, "allocate PATH_MAX test path");
    if (!path) {
        return;
    }

    errno = 0;
    expect_path_errno("stat long path -> ENAMETOOLONG", stat(path, &st), ENAMETOOLONG);
#ifdef SYS_statx
    errno = 0;
    expect_path_errno("statx long path -> ENAMETOOLONG",
                      syscall(SYS_statx, AT_FDCWD, path, 0, STATX_BASIC_STATS, statx_buf),
                      ENAMETOOLONG);
#endif
    errno = 0;
    expect_path_errno("access long path -> ENAMETOOLONG", access(path, F_OK), ENAMETOOLONG);
    errno = 0;
    expect_path_errno("chdir long path -> ENAMETOOLONG", chdir(path), ENAMETOOLONG);
    errno = 0;
    expect_path_errno("openat long path -> ENAMETOOLONG", openat(AT_FDCWD, path, O_RDONLY),
                      ENAMETOOLONG);
    errno = 0;
    expect_path_errno("chroot long path -> ENAMETOOLONG", chroot(path), ENAMETOOLONG);

    ifd = inotify_init1(IN_CLOEXEC);
    CHECK(ifd >= 0, "inotify setup fd");
    if (ifd >= 0) {
        errno = 0;
        CHECK(inotify_add_watch(ifd, path, IN_MODIFY) == -1 && errno == ENAMETOOLONG,
              "inotify_add_watch long path -> ENAMETOOLONG");
        close(ifd);
    }

    errno = 0;
    expect_ret_errno("mknod long path -> ENAMETOOLONG",
                     mknod(path, S_IFIFO | 0600, 0), ENAMETOOLONG);

    errno = 0;
    expect_ret_errno("statfs long path -> ENAMETOOLONG", statfs(path, &sfs),
                     ENAMETOOLONG);

#ifdef SYS_name_to_handle_at
    {
        struct test_file_handle handle = {
            .handle_bytes = sizeof(handle.f_handle),
        };
        int mount_id = -1;

        errno = 0;
        expect_ret_errno("name_to_handle_at long path -> ENAMETOOLONG",
                         syscall(SYS_name_to_handle_at, AT_FDCWD, path, &handle,
                                 &mount_id, 0),
                         ENAMETOOLONG);
    }
#endif

    errno = 0;
    expect_ret_errno("getxattr long path -> ENAMETOOLONG",
                     getxattr(path, "user.test", NULL, 0), ENAMETOOLONG);

    errno = 0;
    expect_ret_errno("truncate long path -> ENAMETOOLONG", truncate(path, 0),
                     ENAMETOOLONG);

    free(path);
}

static void test_raw_alias_min(void)
{
    printf("[TEST] raw syscall alias minimal conformance\n");

#ifdef SYS_creat
    {
        const char *path = "ltp-pilot-raw-creat";
        struct stat st;
        long fd;

        unlink(path);
        errno = 0;
        fd = syscall(SYS_creat, path, 0600);
        CHECK(fd >= 0, "raw SYS_creat creates a file");
        if (fd >= 0) {
            CHECK(close((int)fd) == 0, "raw SYS_creat close fd");
            CHECK(stat(path, &st) == 0 && S_ISREG(st.st_mode),
                  "raw SYS_creat result is a regular file");
            unlink(path);
        }
    }
#else
    CHECK(1, "raw SYS_creat not available on this arch");
#endif

#ifdef SYS_eventfd
    {
        uint64_t value = 0;
        long fd;

        errno = 0;
        fd = syscall(SYS_eventfd, 7);
        CHECK(fd >= 0, "raw SYS_eventfd creates an eventfd");
        if (fd >= 0) {
            CHECK(read((int)fd, &value, sizeof(value)) == (ssize_t)sizeof(value) &&
                      value == 7,
                  "raw SYS_eventfd preserves initval");
            close((int)fd);
        }
    }
#else
    CHECK(1, "raw SYS_eventfd not available on this arch");
#endif
}

int main(void)
{
    printf("================================================\n");
    printf("  TEST: LTP-derived syscall pilot minimal checks\n");
    printf("================================================\n");

    test_pathmax_min();
    test_raw_alias_min();

    printf("------------------------------------------------\n");
    printf("  DONE: %d pass, %d fail\n", pass_count, fail_count);
    printf("================================================\n");
    return fail_count == 0 ? EXIT_SUCCESS : EXIT_FAILURE;
}
