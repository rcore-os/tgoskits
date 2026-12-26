/*
 * Regression coverage for filesystem authorization.
 *
 * Linux requires write+search permission on mutation parents and applies the
 * sticky-directory owner rules to unlink/rmdir/rename.  The test runs the
 * operations from an unprivileged child so a successful mutation cannot be
 * mistaken for the root process's capability bypass.
 */

#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/mount.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef RENAME_NOREPLACE
#define RENAME_NOREPLACE (1U << 0)
#endif
#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif
#ifndef PR_SET_KEEPCAPS
#define PR_SET_KEEPCAPS 8
#endif

#define LINUX_CAPABILITY_VERSION_3 0x20080522U
#define CAP_DAC_OVERRIDE 1
#define CAP_DAC_READ_SEARCH 2

struct capability_header {
    uint32_t version;
    int32_t pid;
};

struct capability_data {
    uint32_t effective;
    uint32_t permitted;
    uint32_t inheritable;
};

static char base[PATH_MAX];
static char protected_dir[PATH_MAX + sizeof("/protected")];
static char sticky_dir[PATH_MAX + sizeof("/sticky")];
static char source[PATH_MAX + sizeof("/source")];
static char protected_file[PATH_MAX + sizeof("/protected/file")];
static char dac_file[PATH_MAX + sizeof("/dac-file")];
static char dac_owner_file[PATH_MAX + sizeof("/dac-owner")];
static char dac_group_file[PATH_MAX + sizeof("/dac-group")];
static char dac_cap_file[PATH_MAX + sizeof("/dac-cap")];
static char protected_dangling_middle[PATH_MAX + sizeof("/protected/dangling-middle")];
static char protected_dangling_path[PATH_MAX + sizeof("/protected/dangling-middle/leaf")];
static char protected_new_file[PATH_MAX + sizeof("/protected/created-by-symlink")];
static char public_dir[PATH_MAX + sizeof("/public")];
static char readonly_dir[PATH_MAX + sizeof("/readonly")];
static char readonly_existing[PATH_MAX + sizeof("/readonly/existing")];
static char protected_link[PATH_MAX + sizeof("/protected/public-link")];
static char public_link_new[PATH_MAX + sizeof("/public/new-through-link")];
static char protected_link_new[PATH_MAX + sizeof("/protected/public-link/new")];
static char dangling_link[PATH_MAX + sizeof("/dangling-link")];
static char sticky_file[PATH_MAX + sizeof("/sticky/root-file")];
static char sticky_target[PATH_MAX + sizeof("/sticky/root-target")];
static char sticky_child[PATH_MAX + sizeof("/sticky/child-file")];
static char dirfd_parent[PATH_MAX + sizeof("/dirfd-parent")];
static char dirfd_root[PATH_MAX + sizeof("/dirfd-parent/opened")];
static char empty_path_source[PATH_MAX + sizeof("/empty-path-source")];
static char empty_path_link[PATH_MAX + sizeof("/public/empty-path-link")];
static char nonempty_empty_flag_link[PATH_MAX + sizeof("/public/nonempty-empty-flag-link")];
static char dirfd_existing[PATH_MAX + sizeof("/dirfd-parent/opened/existing")];
static char dirfd_created_by_openat[PATH_MAX + sizeof("/dirfd-parent/opened/created-by-openat")];
static char dirfd_created_by_mkdirat[PATH_MAX + sizeof("/dirfd-parent/opened/created-by-mkdirat")];
static char dirfd_created_by_linkat[PATH_MAX + sizeof("/dirfd-parent/opened/created-by-linkat")];
static char dirfd_rename_source[PATH_MAX + sizeof("/dirfd-parent/opened/rename-source")];
static char dirfd_rename_target[PATH_MAX + sizeof("/dirfd-parent/opened/rename-target")];
static char mount_a[PATH_MAX + sizeof("/mount-a")];
static char mount_b[PATH_MAX + sizeof("/mount-b")];
static char protected[PATH_MAX + sizeof("/protected")];
static char protected_hardlink[PATH_MAX + sizeof("/protected/link")];
static char protected_missing[PATH_MAX + sizeof("/protected/missing")];
static char protected_missing_dir[PATH_MAX + sizeof("/protected/missing-dir")];
static char protected_missing_source[PATH_MAX + sizeof("/protected/missing-source")];
static char protected_new[PATH_MAX + sizeof("/protected/new")];
static char protected_renamed[PATH_MAX + sizeof("/protected/renamed")];
static char public_directory_link[PATH_MAX + sizeof("/public/directory-link")];
static char public_missing[PATH_MAX + sizeof("/public/missing")];
static char public_missing_link[PATH_MAX + sizeof("/public/missing-link")];
static char public_missing_rename[PATH_MAX + sizeof("/public/missing-rename")];
static char public_parent_link[PATH_MAX + sizeof("/public/parent-link")];
static char readonly_missing[PATH_MAX + sizeof("/readonly/missing")];
static char sticky_new_dir[PATH_MAX + sizeof("/sticky/new-dir")];
static char sticky_renamed[PATH_MAX + sizeof("/sticky/renamed")];
static char sticky_root_dir[PATH_MAX + sizeof("/sticky/root-dir")];
static char sticky_root_link[PATH_MAX + sizeof("/sticky/root-link")];
static int dirfd = -1;
static int empty_path_source_fd = -1;

static int failures;

static void check(int condition, const char *message)
{
    if (condition) {
        printf("PASS: %s\n", message);
    } else {
        printf("FAIL: %s (errno=%d)\n", message, errno);
        failures++;
    }
}

static int create_file(const char *path)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) {
        return -1;
    }
    return close(fd);
}

static int create_seeded_file(const char *path, mode_t mode)
{
    static const char contents[] = "secret";
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, mode);
    if (fd < 0) {
        return -1;
    }
    if (fchmod(fd, mode) < 0) {
        if (close(fd) != 0) perror("close seed file");
        return -1;
    }
    ssize_t written = write(fd, contents, sizeof(contents) - 1);
    int closed = close(fd);
    return written == (ssize_t)(sizeof(contents) - 1) && closed == 0 ? 0 : -1;
}

static int raw_openat(const char *path, int flags)
{
    return (int)syscall(SYS_openat, AT_FDCWD, path, flags, 0);
}

static long renameat2_call(const char *old_path, const char *new_path,
                           unsigned int flags)
{
    return syscall(SYS_renameat2, AT_FDCWD, old_path, AT_FDCWD, new_path, flags);
}

static long symlinkat_call(const char *target, const char *linkpath)
{
    return syscall(SYS_symlinkat, target, AT_FDCWD, linkpath);
}

static void remove_if_present(const char *path)
{
    struct stat st;
    if (lstat(path, &st) != 0) {
        CHECK_CLEANUP(errno == ENOENT, path);
        return;
    }
    int result = S_ISDIR(st.st_mode) ? rmdir(path) : unlink(path);
    char operation[PATH_MAX + 96];
    int saved = errno;
    snprintf(operation, sizeof(operation), "remove fixture entry: %s", path);
    errno = saved;
    CHECK_CLEANUP(result == 0, operation);
}

static void cleanup_dirfd_tree(void)
{
    remove_if_present(dirfd_created_by_openat);
    remove_if_present(dirfd_created_by_mkdirat);
    remove_if_present(dirfd_created_by_linkat);
    remove_if_present(nonempty_empty_flag_link);
    remove_if_present(readonly_existing);
    remove_if_present(dirfd_rename_source);
    remove_if_present(dirfd_rename_target);
    remove_if_present(dirfd_existing);
    remove_if_present(dirfd_root);
    remove_if_present(dirfd_parent);
}

static int run_unprivileged_checks(void)
{
    gid_t supplementary_gid = 1001;
    if (setgroups(1, &supplementary_gid) < 0) {
        perror("setgroups");
        return 1;
    }
    if (setuid(1000) < 0) {
        perror("setuid");
        return 1;
    }

#if defined(SYS_newfstatat) || defined(SYS_fstatat)
#ifdef SYS_newfstatat
    const long fstatat_number = SYS_newfstatat;
#else
    const long fstatat_number = SYS_fstatat;
#endif
    struct stat basic_status;
    errno = 0;
    check(syscall(fstatat_number, AT_FDCWD, protected_file, &basic_status, 0) < 0
              && errno == EACCES,
          "fstatat requires search on the traversed parent");
    check(syscall(fstatat_number, dirfd, "existing", &basic_status, 0) == 0,
          "fstatat does not search above its dirfd starting point");
#endif
#ifdef SYS_statx
    /* The fixed Linux statx output ABI is 256 bytes. Only the result is read. */
    uint64_t extended_status[32];
    errno = 0;
    check(syscall(SYS_statx, AT_FDCWD, protected_file, 0, 0x100, extended_status) < 0
              && errno == EACCES,
          "statx requires search on the traversed parent");
    check(syscall(SYS_statx, dirfd, "existing", 0, 0x100, extended_status) == 0,
          "statx does not search above its dirfd starting point");
#endif

    errno = 0;
    check(symlinkat_call("target", "") < 0 && errno == ENOENT,
          "symlinkat rejects an empty pathname");

    errno = 0;
    check(linkat(AT_FDCWD, source, AT_FDCWD, "", 0) < 0 && errno == ENOENT,
          "linkat rejects an empty destination pathname");

    errno = 0;
    check(renameat2_call("", source, 0) < 0 && errno == ENOENT,
          "renameat2 rejects an empty source pathname");

    errno = 0;
    check(renameat2_call(source, "", 0) < 0 && errno == ENOENT,
          "renameat2 rejects an empty destination pathname");

    errno = 0;
    check(renameat2_call(readonly_missing, source, 0) < 0
              && errno == ENOENT,
          "renameat2 reports a missing source before an unwritable source parent");

    errno = 0;
    check(renameat2_call(public_missing, readonly_dir, 0)
                  < 0
              && errno == ENOENT,
          "renameat2 reports a missing source before an unwritable destination parent");

    errno = 0;
    int inaccessible = open(protected_file, O_RDONLY | O_CREAT, 0600);
    check(inaccessible < 0 && errno == EACCES,
          "open O_CREAT checks an inaccessible parent before opening an existing target");
    if (inaccessible >= 0) {
        CHECK_CLEANUP(close(inaccessible) == 0, "close mutation probe descriptor");
    }

    errno = 0;
    int dac_fd = raw_openat(dac_file, O_RDONLY);
    check(dac_fd < 0 && errno == EACCES,
          "openat denies read access without the selected owner/group/other mode bit");
    if (dac_fd >= 0) {
        CHECK_CLEANUP(close(dac_fd) == 0, "close mutation probe descriptor");
    }
    errno = 0;
    dac_fd = raw_openat(dac_file, O_WRONLY);
    check(dac_fd < 0 && errno == EACCES,
          "openat denies write access without the selected owner/group/other mode bit");
    if (dac_fd >= 0) {
        CHECK_CLEANUP(close(dac_fd) == 0, "close mutation probe descriptor");
    }
    errno = 0;
    dac_fd = raw_openat(dac_file, O_WRONLY | O_TRUNC);
    check(dac_fd < 0 && errno == EACCES,
          "openat denies O_TRUNC without write permission");
    if (dac_fd >= 0) {
        CHECK_CLEANUP(close(dac_fd) == 0, "close mutation probe descriptor");
    }
    errno = 0;
    dac_fd = raw_openat(dac_file, O_RDONLY | O_TRUNC);
    check(dac_fd < 0 && errno == EACCES,
          "openat denies O_RDONLY|O_TRUNC without write permission");
    if (dac_fd >= 0) {
        CHECK_CLEANUP(close(dac_fd) == 0, "close mutation probe descriptor");
    }
    struct stat dac_metadata;
    check(stat(dac_file, &dac_metadata) == 0 && dac_metadata.st_size == 6,
          "denied openat requests leave the protected file unchanged");

    errno = 0;
    dac_fd = raw_openat(dac_file, O_PATH);
    check(dac_fd >= 0, "O_PATH does not require final inode read permission");
    if (dac_fd >= 0) {
        CHECK_CLEANUP(close(dac_fd) == 0, "close mutation probe descriptor");
    }
    errno = 0;
    dac_fd = raw_openat(dac_owner_file, O_RDWR);
    check(dac_fd >= 0, "file owner can open a mode-restricted file");
    if (dac_fd >= 0) {
        CHECK_CLEANUP(close(dac_fd) == 0, "close mutation probe descriptor");
    }
    errno = 0;
    dac_fd = raw_openat(dac_group_file, O_RDWR);
    check(dac_fd >= 0, "supplementary group membership selects group mode bits");
    if (dac_fd >= 0) {
        CHECK_CLEANUP(close(dac_fd) == 0, "close mutation probe descriptor");
    }

    errno = 0;
    check(unlink(protected_missing) < 0
              && errno == EACCES,
          "unlink checks an unsearchable parent before a missing final entry");

    errno = 0;
    check(rmdir(protected_missing_dir) < 0
              && errno == EACCES,
          "rmdir checks an unsearchable parent before a missing final entry");

    errno = 0;
    int dangling_middle = open(protected_dangling_path, O_RDONLY);
    check(dangling_middle < 0 && errno == EACCES,
          "an unsearchable parent beats ENOENT from a dangling intermediate symlink");
    if (dangling_middle >= 0) {
        CHECK_CLEANUP(close(dangling_middle) == 0, "close mutation probe descriptor");
    }

    errno = 0;
    check(mkdir(protected_file, 0700) < 0 && errno == EACCES,
          "mkdir checks an inaccessible parent before an existing target");

    errno = 0;
    check(mkdirat(AT_FDCWD, protected_new, 0700) < 0
              && errno == EACCES,
          "mkdirat rejects an unwritable parent");

    errno = 0;
    check(linkat(AT_FDCWD, source, AT_FDCWD,
                 protected_hardlink, 0) < 0
              && errno == EACCES,
          "linkat rejects an unwritable parent");

    errno = 0;
    check(linkat(AT_FDCWD, empty_path_source, AT_FDCWD, readonly_existing, 0) < 0
              && errno == EEXIST,
          "linkat reports an existing target before destination write permission");

    errno = 0;
    check(dirfd >= 0
              && linkat(dirfd, ".", AT_FDCWD,
                        public_directory_link, 0)
                         < 0
              && errno == EPERM,
          "linkat rejects a directory source before rechecking its dirfd parent");

    errno = 0;
    check(dirfd >= 0 && unlinkat(dirfd, ".", 0) < 0 && errno == EISDIR,
          "unlinkat dirfd dot reports a directory before checking its physical parent");
    const char *parent_results[] = {"..", "../", "./.."};
    for (unsigned i = 0; i < sizeof(parent_results) / sizeof(parent_results[0]); i++) {
        errno = 0;
        check(dirfd >= 0
                  && linkat(dirfd, parent_results[i], AT_FDCWD,
                            public_parent_link, 0) < 0
                  && errno == EPERM,
              "linkat final parent is a directory, not a searched ancestor");
        errno = 0;
        check(dirfd >= 0 && unlinkat(dirfd, parent_results[i], 0) < 0 && errno == EISDIR,
              "unlinkat final parent is a directory, not a searched ancestor");
    }
    const char *parent_searches[] = {"../missing", "../.", "../.."};
    for (unsigned i = 0; i < sizeof(parent_searches) / sizeof(parent_searches[0]); i++) {
        errno = 0;
        check(dirfd >= 0 && unlinkat(dirfd, parent_searches[i], 0) < 0 && errno == EACCES,
              "unlinkat still checks search when traversal continues after parent");
        errno = 0;
        check(dirfd >= 0
                  && linkat(dirfd, parent_searches[i], AT_FDCWD,
                            public_parent_link, 0) < 0
                  && errno == EACCES,
              "linkat still checks search when traversal continues after parent");
    }
    errno = 0;
    check(dirfd >= 0 && unlinkat(dirfd, "..", AT_REMOVEDIR) < 0 && errno == ENOTEMPTY,
          "rmdir dirfd parent reports non-empty before checking outside the dirfd boundary");

    errno = 0;
    check(renameat2_call(source, readonly_existing, RENAME_NOREPLACE) < 0
              && errno == EEXIST,
          "RENAME_NOREPLACE reports an existing target before read-only parent permission");

    int opened_dot = dirfd >= 0 ? openat(dirfd, ".", O_RDONLY | O_DIRECTORY) : -1;
    check(opened_dot >= 0, "openat accepts dot through an opened dirfd");
    if (opened_dot >= 0) {
        CHECK_CLEANUP(close(opened_dot) == 0, "close mutation probe descriptor");
    }

    errno = 0;
    check(dirfd >= 0
              && linkat(AT_FDCWD, empty_path_source, dirfd, ".", 0) < 0
              && errno == EEXIST,
          "linkat checks the dot destination before the dirfd parent");

    errno = 0;
    check(unlinkat(AT_FDCWD, protected_file, 0) < 0 && errno == EACCES,
          "unlinkat rejects an unsearchable parent");

    errno = 0;
    check(renameat2_call(protected_file,
                         protected_renamed, 0)
              < 0
              && errno == EACCES,
          "renameat2 rejects an unsearchable parent");

    errno = 0;
    check(mkdir(protected_dir, 0700) < 0
              && errno == EEXIST,
          "mkdir reports an existing target before checking parent write access");

    errno = 0;
    check(unlink(sticky_file) < 0 && errno == EPERM,
          "sticky directory protects a file owned by another user");
    check(access(sticky_file, F_OK) == 0, "sticky unlink leaves the victim unchanged");

    errno = 0;
    check(rename(sticky_file, sticky_file) == 0,
          "ordinary rename of the same sticky entry is a no-op");

    errno = 0;
    check(rename(sticky_file, sticky_renamed) < 0
              && errno == EPERM,
          "sticky directory protects rename of another user's file");
    check(access(sticky_file, F_OK) == 0, "sticky rename leaves the source unchanged");

    errno = 0;
    int fd = open(dangling_link, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    check(fd < 0 && errno == EACCES,
          "openat O_CREAT rejects a symlink target in an unwritable directory");
    if (fd >= 0) {
        CHECK_CLEANUP(close(fd) == 0, "close mutation probe descriptor");
    }

    errno = 0;
    int through_link = (int)syscall(SYS_openat, AT_FDCWD, protected_link_new,
                               O_WRONLY | O_CREAT | O_EXCL, 0600);
    check(through_link < 0 && errno == EACCES,
          "openat checks an inaccessible directory before following a symlink");
    if (through_link >= 0) {
        CHECK_CLEANUP(close(through_link) == 0, "close mutation probe descriptor");
        CHECK_CLEANUP(unlink(public_link_new) == 0, "remove unexpectedly created symlink target");
    }
    errno = 0;
    check(access(public_link_new, F_OK) < 0 && errno == ENOENT,
          "symlink permission failure leaves the resolved target unchanged");

    errno = 0;
    check(linkat(AT_FDCWD, source, AT_FDCWD, protected_link_new, 0) < 0
              && errno == EACCES,
          "linkat checks an inaccessible parent before a missing symlink target");

    errno = 0;
    check(renameat2_call(source, protected_link_new, 0) < 0 && errno == EACCES,
          "renameat2 checks an inaccessible parent before a missing symlink target");

    errno = 0;
    check(linkat(AT_FDCWD, protected_missing_source,
                 AT_FDCWD, public_missing_link, 0)
                  < 0
              && errno == EACCES,
          "linkat checks the source parent before a missing final entry");

    errno = 0;
    check(renameat2_call(protected_missing_source,
                         public_missing_rename, 0)
              < 0
              && errno == EACCES,
          "renameat2 checks the source parent before a missing final entry");

    errno = 0;
    check(rmdir(sticky_root_dir) < 0
              && errno == EPERM,
          "sticky directory protects another user's directory");

    errno = 0;
    check(mkdir(sticky_new_dir, 0700) == 0,
          "sticky directory still permits creation with write+search access");

    errno = 0;
    check(linkat(AT_FDCWD, source, AT_FDCWD,
                 sticky_root_link, 0) < 0
              && errno == EPERM,
          "linkat rejects a hard link to another user's file");

    if (empty_path_source_fd >= 0) {
        errno = 0;
        check(linkat(empty_path_source_fd, "", AT_FDCWD, empty_path_link, AT_EMPTY_PATH) < 0
                  && errno == ENOENT,
              "linkat AT_EMPTY_PATH requires CAP_DAC_READ_SEARCH");
        check(access(empty_path_link, F_OK) < 0 && errno == ENOENT,
              "failed AT_EMPTY_PATH link leaves the destination unchanged");
    }

    errno = 0;
    check(linkat(AT_FDCWD, empty_path_source, AT_FDCWD,
                 nonempty_empty_flag_link, AT_EMPTY_PATH) == 0,
          "non-empty linkat path ignores AT_EMPTY_PATH capability requirement");
    check(access(nonempty_empty_flag_link, F_OK) == 0,
          "non-empty AT_EMPTY_PATH link creates the destination");

    check(create_file(sticky_child) == 0, "unprivileged user creates its own file");
    errno = 0;
    check(renameat2_call(sticky_child, sticky_target, RENAME_NOREPLACE) < 0
              && errno == EEXIST,
          "RENAME_NOREPLACE reports an existing target before sticky checks");
    check(access(sticky_child, F_OK) == 0 && access(sticky_target, F_OK) == 0,
          "failed RENAME_NOREPLACE leaves both entries unchanged");

    errno = 0;
    check(rename(sticky_child, sticky_target) < 0 && errno == EPERM,
          "sticky rename protects an existing target owned by another user");
    check(access(sticky_child, F_OK) == 0 && access(sticky_target, F_OK) == 0,
          "failed sticky replacement leaves both entries unchanged");
    check(unlink(sticky_child) == 0, "file owner can unlink its own sticky entry");

    errno = 0;
    check(symlink("target", sticky_file) < 0 && errno == EEXIST,
          "symlink reports an existing target in a searchable parent");

    errno = 0;
    check(symlink("target", protected_file) < 0 && errno == EACCES,
          "symlink checks an inaccessible parent before an existing target");

    if (dirfd >= 0) {
        int opened = openat(dirfd, "existing", O_RDONLY);
        check(opened >= 0, "openat uses the opened dirfd as permission boundary");
        if (opened >= 0) {
            CHECK_CLEANUP(close(opened) == 0, "close mutation probe descriptor");
        }

        opened = openat(dirfd, "created-by-openat", O_WRONLY | O_CREAT | O_EXCL, 0600);
        check(opened >= 0, "openat O_CREAT does not recheck the dirfd parent");
        if (opened >= 0) {
            CHECK_CLEANUP(close(opened) == 0, "close mutation probe descriptor");
        }

        check(mkdirat(dirfd, "created-by-mkdirat", 0700) == 0,
              "mkdirat does not recheck the dirfd parent");
        check(linkat(dirfd, "existing", dirfd, "created-by-linkat", 0) == 0,
              "linkat does not recheck the dirfd parent");
        check(unlinkat(dirfd, "created-by-linkat", 0) == 0,
              "unlinkat does not recheck the dirfd parent");

        opened = openat(dirfd, "rename-source", O_WRONLY | O_CREAT | O_EXCL, 0600);
        if (opened >= 0) {
            CHECK_CLEANUP(close(opened) == 0, "close mutation probe descriptor");
        }
        errno = 0;
        check(syscall(SYS_renameat2, dirfd, "rename-source", dirfd, "rename-target", 0) == 0,
              "renameat2 does not recheck the dirfd parent");
    }

    return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : (failures != 0);
}

static int run_dac_read_search_checks(void)
{
    struct capability_header header = {
        .version = LINUX_CAPABILITY_VERSION_3,
        .pid = 0,
    };
    struct capability_data data[2] = {0};

    if (syscall(SYS_prctl, PR_SET_KEEPCAPS, 1, 0, 0, 0) != 0) {
        perror("PR_SET_KEEPCAPS");
        return 1;
    }
    if (setuid(1000) != 0) {
        perror("setuid");
        return 1;
    }

    data[0].effective = 1U << CAP_DAC_READ_SEARCH;
    data[0].permitted = (1U << CAP_DAC_OVERRIDE) | (1U << CAP_DAC_READ_SEARCH);
    if (syscall(SYS_capset, &header, data) != 0) {
        perror("capset(CAP_DAC_READ_SEARCH)");
        return 1;
    }

    errno = 0;
    int fd = open(protected_file, O_RDONLY);
    check(fd >= 0,
          "CAP_DAC_READ_SEARCH permits reading through an unsearchable parent");
    if (fd >= 0) {
        CHECK_CLEANUP(close(fd) == 0, "close mutation probe descriptor");
    }

    errno = 0;
    fd = raw_openat(dac_cap_file, O_WRONLY);
    check(fd < 0 && errno == EACCES,
          "CAP_DAC_READ_SEARCH does not grant write access to a protected inode");
    if (fd >= 0) {
        CHECK_CLEANUP(close(fd) == 0, "close mutation probe descriptor");
    }

    errno = 0;
    check(mkdir(protected_new_file, 0700) < 0 && errno == EACCES,
          "CAP_DAC_READ_SEARCH does not grant parent write permission");

    errno = 0;
    check(mkdir(protected_file, 0700) < 0 && errno == EEXIST,
          "CAP_DAC_READ_SEARCH keeps existing-target precedence");

    errno = 0;
    fd = open(dangling_link, O_WRONLY | O_CREAT, 0600);
    check(fd < 0 && errno == EACCES,
          "CAP_DAC_READ_SEARCH cannot create through a dangling link without write access");
    if (fd >= 0) {
        CHECK_CLEANUP(close(fd) == 0, "close mutation probe descriptor");
    }

    data[0].effective |= 1U << CAP_DAC_OVERRIDE;
    if (syscall(SYS_capset, &header, data) != 0) {
        perror("capset(CAP_DAC_OVERRIDE)");
        return 1;
    }
    errno = 0;
    fd = raw_openat(dac_cap_file, O_WRONLY);
    check(fd >= 0, "CAP_DAC_OVERRIDE permits opening a protected inode for writing");
    if (fd >= 0) {
        CHECK_CLEANUP(close(fd) == 0, "close mutation probe descriptor");
    }

    return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : (failures != 0);
}

static void test_cross_mount_same_inode_rename(void)
{
    int fd_a = -1;
    int fd_b = -1;
    int mounted_a = 0;
    int mounted_b = 0;

    int made_b = 0;
    int made_a = mkdir(mount_a, 0755) == 0;
    if (!made_a || !(made_b = mkdir(mount_b, 0755) == 0)) {
        check(0, "mount independent filesystems for cross-device rename");
        goto cleanup;
    }
    if (mount("tmpfs", mount_a, "tmpfs", 0, NULL) < 0) {
        check(0, "mount independent filesystems for cross-device rename");
        goto cleanup;
    }
    mounted_a = 1;
    if (mount("tmpfs", mount_b, "tmpfs", 0, NULL) < 0) {
        check(0, "mount independent filesystems for cross-device rename");
        goto cleanup;
    }
    mounted_b = 1;

    fd_a = open(mount_a, O_RDONLY | O_DIRECTORY);
    fd_b = open(mount_b, O_RDONLY | O_DIRECTORY);
    check(fd_a >= 0 && fd_b >= 0, "open independent mount roots");
    if (fd_a >= 0 && fd_b >= 0) {
        int file_a = openat(fd_a, "same-inode", O_WRONLY | O_CREAT | O_EXCL, 0600);
        int file_b = openat(fd_b, "same-inode", O_WRONLY | O_CREAT | O_EXCL, 0600);
        if (file_b >= 0) CHECK_CLEANUP(close(file_b) == 0, "close second inode");
        if (file_a >= 0) CHECK_CLEANUP(close(file_a) == 0, "close first inode");

        struct stat stat_a;
        struct stat stat_b;
        check(fstatat(fd_a, "same-inode", &stat_a, 0) == 0
                  && fstatat(fd_b, "same-inode", &stat_b, 0) == 0
                  && stat_a.st_ino == stat_b.st_ino,
              "independent mounts expose equal inode numbers for the regression");
        errno = 0;
        check(renameat(fd_a, "same-inode", fd_b, "same-inode") < 0 && errno == EXDEV,
              "rename across mounts returns EXDEV before inode no-op shortcut");
        check(fstatat(fd_a, "same-inode", &stat_a, 0) == 0
                  && fstatat(fd_b, "same-inode", &stat_b, 0) == 0,
              "cross-mount rename leaves both entries unchanged");
    }
cleanup:
    if (fd_b >= 0) CHECK_CLEANUP(close(fd_b) == 0, "close second mount root");
    if (fd_a >= 0) CHECK_CLEANUP(close(fd_a) == 0, "close first mount root");
    if (mounted_b) CHECK_CLEANUP(umount(mount_b) == 0, "unmount second tmpfs");
    if (mounted_a) CHECK_CLEANUP(umount(mount_a) == 0, "unmount first tmpfs");
    if (made_b) CHECK_CLEANUP(rmdir(mount_b) == 0, "remove second mountpoint");
    if (made_a) CHECK_CLEANUP(rmdir(mount_a) == 0, "remove first mountpoint");
}

int main(void)
{
    TEST_START("dir-mutation-permissions");
    if (test_workspace_path(base, sizeof(base), "permissions") != 0 ||
        mkdir(base, 0755) != 0) {
        perror("create private fixture");
        return EXIT_FAILURE;
    }
    snprintf(protected_dir, sizeof(protected_dir), "%s/protected", base);
    snprintf(sticky_dir, sizeof(sticky_dir), "%s/sticky", base);
    snprintf(source, sizeof(source), "%s/source", base);
    snprintf(protected_file, sizeof(protected_file), "%s/protected/file", base);
    snprintf(dac_file, sizeof(dac_file), "%s/dac-file", base);
    snprintf(dac_owner_file, sizeof(dac_owner_file), "%s/dac-owner", base);
    snprintf(dac_group_file, sizeof(dac_group_file), "%s/dac-group", base);
    snprintf(dac_cap_file, sizeof(dac_cap_file), "%s/dac-cap", base);
    snprintf(protected_dangling_middle, sizeof(protected_dangling_middle), "%s/protected/dangling-middle", base);
    snprintf(protected_dangling_path, sizeof(protected_dangling_path), "%s/protected/dangling-middle/leaf", base);
    snprintf(protected_new_file, sizeof(protected_new_file), "%s/protected/created-by-symlink", base);
    snprintf(public_dir, sizeof(public_dir), "%s/public", base);
    snprintf(readonly_dir, sizeof(readonly_dir), "%s/readonly", base);
    snprintf(readonly_existing, sizeof(readonly_existing), "%s/readonly/existing", base);
    snprintf(protected_link, sizeof(protected_link), "%s/protected/public-link", base);
    snprintf(public_link_new, sizeof(public_link_new), "%s/public/new-through-link", base);
    snprintf(protected_link_new, sizeof(protected_link_new), "%s/protected/public-link/new", base);
    snprintf(dangling_link, sizeof(dangling_link), "%s/dangling-link", base);
    snprintf(sticky_file, sizeof(sticky_file), "%s/sticky/root-file", base);
    snprintf(sticky_target, sizeof(sticky_target), "%s/sticky/root-target", base);
    snprintf(sticky_child, sizeof(sticky_child), "%s/sticky/child-file", base);
    snprintf(dirfd_parent, sizeof(dirfd_parent), "%s/dirfd-parent", base);
    snprintf(dirfd_root, sizeof(dirfd_root), "%s/dirfd-parent/opened", base);
    snprintf(empty_path_source, sizeof(empty_path_source), "%s/empty-path-source", base);
    snprintf(empty_path_link, sizeof(empty_path_link), "%s/public/empty-path-link", base);
    snprintf(nonempty_empty_flag_link, sizeof(nonempty_empty_flag_link), "%s/public/nonempty-empty-flag-link", base);
    snprintf(dirfd_existing, sizeof(dirfd_existing), "%s/dirfd-parent/opened/existing", base);
    snprintf(dirfd_created_by_openat, sizeof(dirfd_created_by_openat), "%s/dirfd-parent/opened/created-by-openat", base);
    snprintf(dirfd_created_by_mkdirat, sizeof(dirfd_created_by_mkdirat), "%s/dirfd-parent/opened/created-by-mkdirat", base);
    snprintf(dirfd_created_by_linkat, sizeof(dirfd_created_by_linkat), "%s/dirfd-parent/opened/created-by-linkat", base);
    snprintf(dirfd_rename_source, sizeof(dirfd_rename_source), "%s/dirfd-parent/opened/rename-source", base);
    snprintf(dirfd_rename_target, sizeof(dirfd_rename_target), "%s/dirfd-parent/opened/rename-target", base);
    snprintf(mount_a, sizeof(mount_a), "%s/mount-a", base);
    snprintf(mount_b, sizeof(mount_b), "%s/mount-b", base);
    snprintf(protected, sizeof(protected), "%s/protected", base);
    snprintf(protected_hardlink, sizeof(protected_hardlink), "%s/protected/link", base);
    snprintf(protected_missing, sizeof(protected_missing), "%s/protected/missing", base);
    snprintf(protected_missing_dir, sizeof(protected_missing_dir), "%s/protected/missing-dir", base);
    snprintf(protected_missing_source, sizeof(protected_missing_source), "%s/protected/missing-source", base);
    snprintf(protected_new, sizeof(protected_new), "%s/protected/new", base);
    snprintf(protected_renamed, sizeof(protected_renamed), "%s/protected/renamed", base);
    snprintf(public_directory_link, sizeof(public_directory_link), "%s/public/directory-link", base);
    snprintf(public_missing, sizeof(public_missing), "%s/public/missing", base);
    snprintf(public_missing_link, sizeof(public_missing_link), "%s/public/missing-link", base);
    snprintf(public_missing_rename, sizeof(public_missing_rename), "%s/public/missing-rename", base);
    snprintf(public_parent_link, sizeof(public_parent_link), "%s/public/parent-link", base);
    snprintf(readonly_missing, sizeof(readonly_missing), "%s/readonly/missing", base);
    snprintf(sticky_new_dir, sizeof(sticky_new_dir), "%s/sticky/new-dir", base);
    snprintf(sticky_renamed, sizeof(sticky_renamed), "%s/sticky/renamed", base);
    snprintf(sticky_root_dir, sizeof(sticky_root_dir), "%s/sticky/root-dir", base);
    snprintf(sticky_root_link, sizeof(sticky_root_link), "%s/sticky/root-link", base);

    /* Save the runner directory's mode for the credential checks; reap children, close
     * descriptors, remove entries and restore that mode on both outcomes. */
    const char *runner_dir = getenv("STARRY_TEST_TMPDIR");
    struct stat runner_stat;
    int changed_mode = 0;
    if (stat(runner_dir, &runner_stat) != 0 ||
        chmod(runner_dir, (runner_stat.st_mode & 07777) | 0111) != 0) {
        check(0, "allow child credentials to traverse the workspace");
        goto cleanup;
    }
    changed_mode = 1;
    check(mkdir(protected_dir, 0700) == 0, "create protected directory");
    check(mkdir(public_dir, 0777) == 0, "create public directory");
    check(chmod(public_dir, 0777) == 0, "make public directory writable");
    check(mkdir(readonly_dir, 0555) == 0, "create searchable read-only directory");
    check(create_file(readonly_existing) == 0,
          "create existing target in searchable read-only directory");
    check(chmod(readonly_dir, 0555) == 0, "make read-only directory unwritable");
    check(create_file(source) == 0, "create hard-link source");
    check(create_file(empty_path_source) == 0, "create AT_EMPTY_PATH source");
    check(chown(empty_path_source, 1000, 1000) == 0,
          "assign AT_EMPTY_PATH source to the unprivileged user");
    empty_path_source_fd = open(empty_path_source, O_RDONLY);
    check(empty_path_source_fd >= 0, "open AT_EMPTY_PATH source before dropping privileges");
    check(create_file(protected_file) == 0, "create protected victim");
    check(chmod(protected_file, 0644) == 0,
          "make protected victim readable after setup");
    check(create_seeded_file(dac_file, 0600) == 0, "create mode-protected victim");
    check(create_seeded_file(dac_owner_file, 0600) == 0, "create owner-mode fixture");
    check(chown(dac_owner_file, 1000, 1000) == 0, "assign owner-mode fixture to the child");
    check(create_seeded_file(dac_group_file, 0060) == 0, "create supplementary-group fixture");
    check(chown(dac_group_file, 0, 1001) == 0,
          "assign supplementary-group fixture to the selected group");
    check(create_seeded_file(dac_cap_file, 0600) == 0, "create capability fixture");
    check(symlink(public_dir, protected_link) == 0,
          "create symlink through protected directory");
    check(symlink("missing-target", protected_dangling_middle) == 0,
          "create dangling intermediate symlink in protected directory");
    check(symlink(protected_new_file, dangling_link) == 0, "create dangling symlink");
    check(mkdir(sticky_dir, 01777) == 0, "create sticky directory");
    check(chmod(sticky_dir, 01777) == 0, "restore sticky directory permissions");
    struct stat sticky_metadata;
    check(stat(sticky_dir, &sticky_metadata) == 0
              && (sticky_metadata.st_mode & 07777) == 01777,
          "sticky directory keeps mode 01777 after setup");
    check(create_file(sticky_file) == 0, "create sticky victim");
    check(create_file(sticky_target) == 0, "create sticky replacement target");
    check(mkdir(sticky_root_dir, 0700) == 0,
          "create sticky directory victim");

    check(mkdir(dirfd_parent, 0755) == 0, "create dirfd parent");
    check(mkdir(dirfd_root, 0700) == 0, "create dirfd target");
    check(chown(dirfd_root, 1000, 1000) == 0, "assign dirfd target to unprivileged user");
    check(create_file(dirfd_existing) == 0, "create dirfd existing entry");
    check(chown(dirfd_existing, 1000, 1000) == 0,
          "assign dirfd source entry to unprivileged user");
    check(chmod(dirfd_existing, 0644) == 0, "make dirfd existing entry readable");
    dirfd = open(dirfd_root, O_RDONLY | O_DIRECTORY);
    check(dirfd >= 0, "open dirfd before restricting its parent");
    check(chmod(dirfd_parent, 0700) == 0, "remove search permission from dirfd parent");

    test_cross_mount_same_inode_rename();
    if (__cleanup_failure)
        goto cleanup;

    pid_t child = fork();
    check(child >= 0, "fork unprivileged test process");
    if (child == 0) {
        int result = run_unprivileged_checks();
        fflush(stdout);
        _exit(result);
    }
    int status = 0;
    pid_t waited = -1;
    if (child > 0) {
        do {
            waited = waitpid(child, &status, 0);
        } while (waited < 0 && errno == EINTR);
    }
    if (child > 0) {
        CHECK_CLEANUP(waited == child, "reap directory mutation child");
        errno = 0;
        CHECK_CLEANUP(waited != child || !WIFEXITED(status) ||
                      WEXITSTATUS(status) != STARRY_TEST_STATUS_CLEANUP_FAILED,
                      "verify directory mutation child cleanup");
    }
    check(child > 0 && waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "all unprivileged mutations are rejected or authorized");
    if (child > 0 && waited == child && WIFSIGNALED(status)) {
        printf("FAIL: unprivileged child terminated by signal %d\n", WTERMSIG(status));
    }

    if (__cleanup_failure)
        goto cleanup;
    child = fork();
    check(child >= 0, "fork CAP_DAC_READ_SEARCH test process");
    if (child == 0) {
        int result = run_dac_read_search_checks();
        fflush(stdout);
        _exit(result);
    }
    status = 0;
    waited = -1;
    if (child > 0) {
        do {
            waited = waitpid(child, &status, 0);
        } while (waited < 0 && errno == EINTR);
    }
    if (child > 0) {
        CHECK_CLEANUP(waited == child, "reap directory mutation child");
        errno = 0;
        CHECK_CLEANUP(waited != child || !WIFEXITED(status) ||
                      WEXITSTATUS(status) != STARRY_TEST_STATUS_CLEANUP_FAILED,
                      "verify directory mutation child cleanup");
    }
    check(child > 0 && waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "CAP_DAC_READ_SEARCH bypasses only read/search checks");
    if (child > 0 && waited == child && WIFSIGNALED(status)) {
        printf("FAIL: CAP_DAC_READ_SEARCH child terminated by signal %d\n",
               WTERMSIG(status));
    }

cleanup:
    if (dirfd >= 0) CHECK_CLEANUP(close(dirfd) == 0, "close retained dirfd");
    if (empty_path_source_fd >= 0)
        CHECK_CLEANUP(close(empty_path_source_fd) == 0, "close AT_EMPTY_PATH source");
    cleanup_dirfd_tree();
    remove_if_present(sticky_new_dir);
    remove_if_present(sticky_root_dir);
    remove_if_present(sticky_target);
    remove_if_present(sticky_file);
    remove_if_present(sticky_renamed);
    remove_if_present(sticky_root_link);
    remove_if_present(sticky_child);
    remove_if_present(sticky_dir);
    remove_if_present(dangling_link);
    remove_if_present(protected_dangling_middle);
    remove_if_present(protected_new_file);
    remove_if_present(protected_file);
    remove_if_present(dac_file);
    remove_if_present(dac_owner_file);
    remove_if_present(dac_group_file);
    remove_if_present(dac_cap_file);
    remove_if_present(public_link_new);
    remove_if_present(readonly_dir);
    remove_if_present(protected_link);
    remove_if_present(protected_new);
    remove_if_present(protected_renamed);
    remove_if_present(protected_hardlink);
    remove_if_present(protected_dir);
    remove_if_present(empty_path_link);
    remove_if_present(mount_b);
    remove_if_present(mount_a);
    remove_if_present(public_directory_link);
    remove_if_present(public_parent_link);
    remove_if_present(public_missing_link);
    remove_if_present(public_missing_rename);
    remove_if_present(public_dir);
    remove_if_present(source);
    remove_if_present(empty_path_source);
    remove_if_present(base);
    if (changed_mode) {
        CHECK_CLEANUP(chmod(runner_dir, runner_stat.st_mode & 07777) == 0, "restore workspace mode");
        struct stat restored;
        errno = 0;
        CHECK_CLEANUP(stat(runner_dir, &restored) == 0 &&
                      (restored.st_mode & 07777) == (runner_stat.st_mode & 07777),
                      "verify restored workspace mode");
    }

    printf("DIR_MUTATION_PERMISSIONS_TEST_%s\n", failures == 0 && !__cleanup_failure ? "PASSED" : "FAILED");
    return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : (failures != 0);
}
