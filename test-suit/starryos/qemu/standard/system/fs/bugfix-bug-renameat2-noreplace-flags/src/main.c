#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef RENAME_NOREPLACE
#define RENAME_NOREPLACE (1U << 0)
#endif

static int passed;
static int failed;

#define CHECK(cond, msg) \
    do { \
        if (cond) { \
            printf("  [OK] %s\n", (msg)); \
            passed++; \
        } else { \
            printf("  [FAIL] %s (errno=%d %s)\n", (msg), errno, strerror(errno)); \
            failed++; \
        } \
    } while (0)

static int renameat2_sys(const char *old_path, const char *new_path,
                         unsigned int flags)
{
    return (int)syscall(SYS_renameat2, AT_FDCWD, old_path, AT_FDCWD, new_path,
                        flags);
}

static void remove_path(const char *path)
{
    unlink(path);
    rmdir(path);
}

static int write_file(const char *path, const char *data)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) {
        return -1;
    }

    size_t len = strlen(data);
    ssize_t written = write(fd, data, len);
    int saved = errno;
    close(fd);
    errno = saved;
    return written == (ssize_t)len ? 0 : -1;
}

static int read_file_string(const char *path, char *buf, size_t len)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }

    ssize_t n = read(fd, buf, len - 1);
    int saved = errno;
    close(fd);
    errno = saved;
    if (n < 0) {
        return -1;
    }

    buf[n] = '\0';
    return 0;
}

static void cleanup(const char *base, const char *old_path, const char *new_path,
                    const char *target_path)
{
    remove_path(old_path);
    remove_path(new_path);
    remove_path(target_path);
    remove_path(base);
}

static void check_move_pair(int fd, int from_wd, int to_wd, unsigned type_mask)
{
    _Alignas(struct inotify_event) char buf[512];
    const int watches[] = { from_wd, to_wd };
    ssize_t count = read(fd, buf, sizeof(buf));
    size_t offset = 0;
    unsigned cookie = 0;
    const char *names[] = { "old", "new" };
    const unsigned masks[] = { IN_MOVED_FROM, IN_MOVED_TO };
    int matched = 0;
    while (count > 0 && matched < 2 && (size_t)count - offset >= sizeof(struct inotify_event)) {
        struct inotify_event event;
        memcpy(&event, buf + offset, sizeof(event));
        offset += sizeof(event);
        if (event.len > (size_t)count - offset || event.len <= strlen(names[matched]) ||
            memcmp(buf + offset, names[matched], strlen(names[matched]) + 1) != 0 ||
            event.wd != watches[matched] || event.mask != (masks[matched] | type_mask) ||
            event.cookie == 0 || (matched == 1 && event.cookie != cookie))
            break;
        cookie = event.cookie;
        offset += event.len;
        matched++;
    }
    CHECK(matched == 2 && offset == (size_t)count,
          "rename delivers ordered old/new events with a shared nonzero cookie");
}

/* Failed and no-op renames must leave the queue empty. A completed move
 * must report both names on their parent watches with one nonzero cookie. */
static void check_move_events(const char *dir, const char *old_path,
                              const char *new_path, const char *target_path)
{
    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    CHECK(fd >= 0, "create inotify instance");
    if (fd < 0)
        return;
    int wd = inotify_add_watch(fd, dir, IN_MOVED_FROM | IN_MOVED_TO);
    CHECK(wd >= 0, "watch rename parent");
    if (wd < 0) {
        close(fd);
        return;
    }

    CHECK(renameat2_sys(old_path, new_path, RENAME_NOREPLACE) == -1 &&
              errno == EEXIST, "failed rename before observing events");
    CHECK(renameat2_sys(old_path, old_path, 0) == 0, "same-name rename succeeds");
    _Alignas(struct inotify_event) char buf[512];
    CHECK(read(fd, buf, sizeof(buf)) == -1 && errno == EAGAIN,
          "failed and no-op renames emit no move events");
    CHECK(renameat2_sys(old_path, new_path, 0) == 0, "replace watched entry");

    check_move_pair(fd, wd, wd, 0);

    CHECK(mkdir(target_path, 0700) == 0, "create second watched parent");
    CHECK(mkdir(old_path, 0700) == 0, "create directory to move");
    int target = open(target_path, O_DIRECTORY | O_RDONLY);
    int target_wd = inotify_add_watch(fd, target_path, IN_MOVED_TO);
    CHECK(target >= 0 && target_wd >= 0, "open and watch destination directory");
    if (target >= 0 && target_wd >= 0) {
        CHECK(syscall(SYS_renameat2, AT_FDCWD, old_path, target, "new", 0) == 0,
              "move directory across watched parents using dirfd");
        check_move_pair(fd, wd, target_wd, IN_ISDIR);
        unlinkat(target, "new", AT_REMOVEDIR);
    }
    if (target >= 0)
        close(target);
    rmdir(old_path);
    rmdir(target_path);
    close(fd);
}

/* Two mount paths to one inode must share one watch in an instance. */
static void check_bind_alias_watch(const char *dir, const char *old_path,
                                   const char *new_path, const char *alias)
{
    int fd = -1;
    CHECK(mkdir(alias, 0700) == 0, "create bind mount target");
    if (mount(dir, alias, NULL, MS_BIND, NULL) != 0) {
        CHECK(0, "bind mount watched directory");
        rmdir(alias);
        return;
    }
    CHECK(renameat2_sys(new_path, old_path, 0) == 0, "prepare source for alias watch");
    fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    int wd = fd >= 0 ? inotify_add_watch(fd, dir, IN_MOVED_FROM) : -1;
    int alias_wd = fd >= 0 ? inotify_add_watch(fd, alias, IN_MOVED_TO | IN_MASK_ADD) : -1;
    CHECK(wd >= 0 && wd == alias_wd, "bind aliases reuse the same watch descriptor");
    errno = 0;
    CHECK(inotify_add_watch(fd, alias, IN_MOVED_TO | IN_MASK_CREATE) == -1 && errno == EEXIST,
          "IN_MASK_CREATE rejects an existing inode watch");
    errno = 0;
    CHECK(inotify_add_watch(fd, alias, IN_MOVED_TO | IN_MASK_ADD | IN_MASK_CREATE) == -1 &&
              errno == EINVAL, "incompatible watch update flags are rejected");
    if (wd >= 0 && alias_wd >= 0) {
        CHECK(renameat2_sys(old_path, new_path, 0) == 0, "rename child under bind aliases");
        check_move_pair(fd, wd, wd, 0);
    }
    if (fd >= 0)
        close(fd);
    CHECK(umount(alias) == 0, "unmount bind alias");
    CHECK(rmdir(alias) == 0, "remove bind mount target");
}

int main(void)
{
    const char *base = "/tmp/bug_renameat2_noreplace_flags";
    const char *old_path = "/tmp/bug_renameat2_noreplace_flags/old";
    const char *new_path = "/tmp/bug_renameat2_noreplace_flags/new";
    const char *target_path = "/tmp/bug_renameat2_noreplace_flags/target";
    const char *bad_user_ptr = (const char *)-1;
    char buf[64];
    struct stat st;

    printf("=== bug-renameat2-noreplace-flags ===\n");

    cleanup(base, old_path, new_path, target_path);
    CHECK(mkdir(base, 0700) == 0, "mkdir test directory");

    CHECK(write_file(old_path, "old-data") == 0, "create old file");
    CHECK(write_file(new_path, "new-data") == 0, "create existing destination");
    errno = 0;
    CHECK(renameat2_sys(old_path, new_path, RENAME_NOREPLACE) == -1 &&
              errno == EEXIST,
          "RENAME_NOREPLACE rejects existing destination with EEXIST");
    CHECK(read_file_string(old_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "old-data") == 0,
          "old file remains after RENAME_NOREPLACE EEXIST");
    CHECK(read_file_string(new_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "new-data") == 0,
          "destination remains after RENAME_NOREPLACE EEXIST");

    cleanup(base, old_path, new_path, target_path);
    CHECK(mkdir(base, 0700) == 0, "recreate test directory for missing source");
    CHECK(write_file(new_path, "new-data") == 0,
          "create destination before missing-source rename");
    errno = 0;
    CHECK(renameat2_sys(old_path, new_path, RENAME_NOREPLACE) == -1 &&
              errno == ENOENT,
          "RENAME_NOREPLACE reports ENOENT when source leaf is missing");
    CHECK(read_file_string(new_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "new-data") == 0,
          "missing-source no-replace leaves destination unchanged");

    cleanup(base, old_path, new_path, target_path);
    CHECK(mkdir(base, 0700) == 0, "recreate test directory for symlink target");
    CHECK(write_file(old_path, "old-data") == 0, "create source for symlink target");
    CHECK(write_file(target_path, "target-data") == 0,
          "create existing symlink target");
    CHECK(symlink(target_path, new_path) == 0, "create destination symlink");
    errno = 0;
    CHECK(renameat2_sys(old_path, new_path, RENAME_NOREPLACE) == -1 &&
              errno == EEXIST,
          "RENAME_NOREPLACE rejects destination symlink with EEXIST");
    CHECK(lstat(new_path, &st) == 0 && S_ISLNK(st.st_mode),
          "destination symlink remains a symlink after EEXIST");
    CHECK(read_file_string(old_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "old-data") == 0,
          "source remains after symlink destination EEXIST");
    CHECK(read_file_string(target_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "target-data") == 0,
          "symlink target remains unchanged after EEXIST");

    cleanup(base, old_path, new_path, target_path);
    CHECK(mkdir(base, 0700) == 0,
          "recreate test directory for dangling symlink target");
    CHECK(write_file(old_path, "old-data") == 0,
          "create source for dangling symlink target");
    CHECK(symlink(target_path, new_path) == 0,
          "create dangling destination symlink");
    errno = 0;
    CHECK(renameat2_sys(old_path, new_path, RENAME_NOREPLACE) == -1 &&
              errno == EEXIST,
          "RENAME_NOREPLACE treats dangling destination symlink as existing");
    CHECK(lstat(new_path, &st) == 0 && S_ISLNK(st.st_mode),
          "dangling destination symlink remains after EEXIST");
    CHECK(read_file_string(old_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "old-data") == 0,
          "source remains after dangling symlink EEXIST");
    errno = 0;
    CHECK(stat(new_path, &st) == -1 && errno == ENOENT,
          "dangling destination symlink target is still absent");

    cleanup(base, old_path, new_path, target_path);
    CHECK(mkdir(base, 0700) == 0, "recreate test directory");
    CHECK(write_file(old_path, "move-data") == 0, "create source for no-replace success");
    errno = 0;
    CHECK(renameat2_sys(old_path, new_path, RENAME_NOREPLACE) == 0,
          "RENAME_NOREPLACE succeeds when destination is absent");
    CHECK(stat(old_path, &st) == -1 && errno == ENOENT,
          "old file disappears after successful no-replace rename");
    CHECK(read_file_string(new_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "move-data") == 0,
          "destination receives source content after no-replace rename");

    cleanup(base, old_path, new_path, target_path);
    CHECK(mkdir(base, 0700) == 0, "recreate test directory for invalid flags");
    CHECK(write_file(old_path, "invalid-data") == 0, "create source for invalid flags");
    errno = 0;
    CHECK(renameat2_sys(old_path, new_path, 0x80000000U) == -1 &&
              errno == EINVAL,
          "renameat2 rejects unknown flags with EINVAL");
    CHECK(read_file_string(old_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "invalid-data") == 0,
          "invalid flags leave source file in place");
    CHECK(stat(new_path, &st) == -1 && errno == ENOENT,
          "invalid flags do not create destination");

    errno = 0;
    CHECK(renameat2_sys(bad_user_ptr, new_path, 0x80000000U) == -1 &&
              errno == EINVAL,
          "renameat2 invalid flags take precedence over bad old_path");
    CHECK(stat(new_path, &st) == -1 && errno == ENOENT,
          "invalid flags with bad old_path do not create destination");

    errno = 0;
    CHECK(renameat2_sys(old_path, bad_user_ptr, 0x80000000U) == -1 &&
              errno == EINVAL,
          "renameat2 invalid flags take precedence over bad new_path");
    CHECK(read_file_string(old_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "invalid-data") == 0,
          "invalid flags with bad new_path leave source file in place");

    cleanup(base, old_path, new_path, target_path);
    CHECK(mkdir(base, 0700) == 0, "recreate test directory for flags=0");
    CHECK(write_file(old_path, "replace-data") == 0, "create source for normal rename");
    CHECK(write_file(new_path, "existing-data") == 0, "create target for normal rename");
    errno = 0;
    check_move_events(base, old_path, new_path, target_path);
    CHECK(read_file_string(new_path, buf, sizeof(buf)) == 0 &&
              strcmp(buf, "replace-data") == 0,
          "flags=0 replacement writes source content to destination");

    check_bind_alias_watch(base, old_path, new_path, target_path);
    cleanup(base, old_path, new_path, target_path);

    printf("\n=== result: %d passed, %d failed ===\n", passed, failed);
    if (failed == 0) {
        printf("TEST PASSED\n");
    } else {
        printf("TEST FAILED\n");
    }
    return failed == 0 ? EXIT_SUCCESS : EXIT_FAILURE;
}
