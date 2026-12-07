#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdalign.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static long raw_inotify_add_watch(int fd, const char *path, uint32_t mask)
{
    return syscall(SYS_inotify_add_watch, fd, path, mask);
}

static void require(int condition, const char *operation)
{
    if (!condition) {
        fprintf(stderr, "FAIL: %s (errno=%d: %s)\n", operation, errno, strerror(errno));
        exit(1);
    }
}

static void read_expected_event(int fd, int expected_wd, uint32_t expected_mask,
                                const char *expected_name, const char *label)
{
    alignas(struct inotify_event) char buf[256];
    memset(buf, 0, sizeof(buf));
    ssize_t n = read(fd, buf, sizeof(buf));
    require(n >= (ssize_t)sizeof(struct inotify_event), label);

    struct inotify_event *ev = (struct inotify_event *)buf;
    require(ev->wd == expected_wd, "event wd matches watch descriptor");
    require((ev->mask & expected_mask) == expected_mask, "event mask matches expected bits");
    if (expected_name != NULL) {
        require(ev->len > 0 && strcmp(ev->name, expected_name) == 0,
                "event name matches expected filename");
    } else {
        require(ev->len == 0, "event has no filename");
    }
}

static void test_nonblocking_inotify(const char *dir)
{
    char path[256];
    snprintf(path, sizeof(path), "%s/hello.txt", dir);

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd >= 0, "inotify_init1(IN_NONBLOCK | IN_CLOEXEC)");

    int wd = inotify_add_watch(fd, dir, IN_CREATE | IN_MODIFY | IN_DELETE);
    require(wd >= 0, "inotify_add_watch on directory");

    /* Empty queue on nonblocking fd returns EAGAIN. */
    alignas(struct inotify_event) char buf[256];
    errno = 0;
    require(read(fd, buf, sizeof(buf)) == -1 && errno == EAGAIN,
            "empty nonblocking inotify read returns EAGAIN");

    int file_fd = open(path, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(file_fd >= 0, "create watched file");

    /*
     * Buffer is large enough for the fixed header (16 bytes), but too small for
     * the queued event carrying "hello.txt". Linux requires EINVAL without
     * consuming the event.
     */
    char small_buf[sizeof(struct inotify_event)];
    errno = 0;
    ssize_t short_ret = read(fd, small_buf, sizeof(small_buf));
    require(short_ret == -1 && errno == EINVAL,
            "nonblocking short read for named event returns EINVAL");

    read_expected_event(fd, wd, IN_CREATE, "hello.txt",
                        "named IN_CREATE event remains readable after EINVAL");

    require(write(file_fd, "data", 4) == 4, "write watched file");
    require(close(file_fd) == 0, "close watched file");
    read_expected_event(fd, wd, IN_MODIFY, "hello.txt",
                        "read IN_MODIFY event for watched file");

    require(unlink(path) == 0, "unlink watched file");
    read_expected_event(fd, wd, IN_DELETE, "hello.txt",
                        "read IN_DELETE event for watched file");

    require(inotify_rm_watch(fd, wd) == 0, "inotify_rm_watch");
    read_expected_event(fd, wd, IN_IGNORED, NULL,
                        "inotify_rm_watch emits IN_IGNORED");

    require(close(fd) == 0, "close nonblocking inotify fd");
}

static void test_blocking_short_read(const char *dir)
{
    char path[256];
    snprintf(path, sizeof(path), "%s/block.txt", dir);

    int fd = inotify_init1(IN_CLOEXEC);
    require(fd >= 0, "inotify_init1(IN_CLOEXEC)");

    int wd = inotify_add_watch(fd, dir, IN_CREATE);
    require(wd >= 0, "inotify_add_watch on blocking fd");

    int file_fd = open(path, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(file_fd >= 0, "create file for blocking short read test");
    require(close(file_fd) == 0, "close file for blocking short read test");

    /*
     * Blocking read with a buffer smaller than the queued named event must
     * fail immediately with EINVAL rather than spinning or blocking.
     */
    char small_buf[sizeof(struct inotify_event)];
    errno = 0;
    ssize_t short_ret = read(fd, small_buf, sizeof(small_buf));
    require(short_ret == -1 && errno == EINVAL,
            "blocking short read for named event returns EINVAL");

    read_expected_event(fd, wd, IN_CREATE, "block.txt",
                        "queued event on blocking fd remains readable after EINVAL");

    require(unlink(path) == 0, "unlink blocking test file");
    require(close(fd) == 0, "close blocking inotify fd");
}

static void test_add_watch_flags_and_order(const char *dir)
{
    char file_path[256];
    char sub_dir[256];
    char sym_dir[256];
    char sym_file[256];
    char work_a[256];
    char work_b[256];
    snprintf(file_path, sizeof(file_path), "%s/regular.txt", dir);
    snprintf(sub_dir, sizeof(sub_dir), "%s/subdir", dir);
    snprintf(sym_dir, sizeof(sym_dir), "%s/sym_dir", dir);
    snprintf(sym_file, sizeof(sym_file), "%s/sym_file", dir);
    snprintf(work_a, sizeof(work_a), "%s/subdir/a.txt", dir);
    snprintf(work_b, sizeof(work_b), "%s/subdir/b.txt", dir);

    int reg_fd = open(file_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(reg_fd >= 0, "create regular file for add_watch flags test");
    require(mkdir(sub_dir, 0755) == 0, "create subdir for add_watch flags test");
    require(symlink(sub_dir, sym_dir) == 0, "create symlink to subdir");
    require(symlink(file_path, sym_file) == 0, "create symlink to regular file");

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd >= 0, "inotify_init1 for add_watch flags test");

    /*
     * Linux check order in SYSCALL_DEFINE3(inotify_add_watch):
     * 1. Reject unknown bits or empty mask with EINVAL before fd lookup.
     * 2. Resolve fd (EBADF) before IN_MASK_ADD|IN_MASK_CREATE check or path lookup.
     * 3. Reject conflicting IN_MASK_ADD|IN_MASK_CREATE and non-inotify fd (EINVAL)
     *    before path lookup.
     */
    errno = 0;
    require(raw_inotify_add_watch(-1, "/nonexistent_inotify_path", 0x00800000u) == -1 &&
                errno == EINVAL,
            "unknown mask bit returns EINVAL before EBADF/ENOENT");

    errno = 0;
    require(raw_inotify_add_watch(-1, "/nonexistent_inotify_path", 0) == -1 &&
                errno == EINVAL,
            "zero mask returns EINVAL before EBADF/ENOENT");

    errno = 0;
    require(raw_inotify_add_watch(-1, "/nonexistent_inotify_path", IN_CREATE) == -1 &&
                errno == EBADF,
            "invalid fd returns EBADF before ENOENT");

    errno = 0;
    require(raw_inotify_add_watch(-1, "/nonexistent_inotify_path",
                                  IN_CREATE | IN_MASK_ADD | IN_MASK_CREATE) == -1 &&
                errno == EBADF,
            "invalid fd returns EBADF before IN_MASK_ADD|IN_MASK_CREATE EINVAL");

    errno = 0;
    require(raw_inotify_add_watch(reg_fd, "/nonexistent_inotify_path", IN_CREATE) == -1 &&
                errno == EINVAL,
            "non-inotify fd returns EINVAL before ENOENT");

    errno = 0;
    require(raw_inotify_add_watch(fd, sub_dir,
                                  IN_CREATE | IN_MASK_ADD | IN_MASK_CREATE) == -1 &&
                errno == EINVAL,
            "IN_MASK_ADD with IN_MASK_CREATE returns EINVAL");

    /* IN_ONLYDIR and IN_DONT_FOLLOW semantics. */
    errno = 0;
    require(raw_inotify_add_watch(fd, file_path, IN_MODIFY | IN_ONLYDIR) == -1 &&
                errno == ENOTDIR,
            "IN_ONLYDIR rejects regular file with ENOTDIR");

    errno = 0;
    require(raw_inotify_add_watch(fd, sym_dir,
                                  IN_CREATE | IN_ONLYDIR | IN_DONT_FOLLOW) == -1 &&
                errno == ENOTDIR,
            "IN_ONLYDIR | IN_DONT_FOLLOW rejects symlink to dir with ENOTDIR");

    long wd_dir = raw_inotify_add_watch(fd, sym_dir, IN_CREATE | IN_ONLYDIR | IN_MASK_CREATE);
    require(wd_dir >= 0, "IN_ONLYDIR | IN_MASK_CREATE follows symlink to subdir");

    /* Existing watch rejects IN_MASK_CREATE with EEXIST. */
    errno = 0;
    require(raw_inotify_add_watch(fd, sub_dir, IN_DELETE | IN_MASK_CREATE) == -1 &&
                errno == EEXIST,
            "IN_MASK_CREATE on already-watched directory returns EEXIST");

    /* IN_MASK_ADD merges new event bits into existing watch without dropping IN_CREATE. */
    long wd_added = raw_inotify_add_watch(fd, sub_dir, IN_DELETE | IN_MASK_ADD);
    require(wd_added == wd_dir, "IN_MASK_ADD returns existing watch descriptor");

    int a_fd = open(work_a, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(a_fd >= 0, "create file after IN_MASK_ADD");
    require(close(a_fd) == 0, "close file after IN_MASK_ADD");
    read_expected_event(fd, (int)wd_dir, IN_CREATE, "a.txt",
                        "IN_MASK_ADD preserves existing IN_CREATE mask");

    require(unlink(work_a) == 0, "unlink file after IN_MASK_ADD");
    read_expected_event(fd, (int)wd_dir, IN_DELETE, "a.txt",
                        "IN_MASK_ADD adds IN_DELETE mask");

    /* Updating without IN_MASK_ADD replaces the existing mask (drops IN_CREATE). */
    long wd_replaced = raw_inotify_add_watch(fd, sub_dir, IN_DELETE);
    require(wd_replaced == wd_dir, "replace watch returns existing watch descriptor");

    a_fd = open(work_a, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(a_fd >= 0, "create file after mask replace");
    require(close(a_fd) == 0, "close file after mask replace");
    alignas(struct inotify_event) char empty_buf[256];
    errno = 0;
    require(read(fd, empty_buf, sizeof(empty_buf)) == -1 && errno == EAGAIN,
            "mask replace drops previous IN_CREATE bit");

    require(unlink(work_a) == 0, "unlink file after mask replace");
    read_expected_event(fd, (int)wd_dir, IN_DELETE, "a.txt",
                        "mask replace keeps new IN_DELETE bit");

    require(inotify_rm_watch(fd, (int)wd_dir) == 0, "remove subdir watch");
    read_expected_event(fd, (int)wd_dir, IN_IGNORED, NULL,
                        "removing subdir watch emits IN_IGNORED");

    /* IN_DONT_FOLLOW watches the symlink itself rather than its target file. */
    long wd_sym = raw_inotify_add_watch(fd, sym_file, IN_MODIFY | IN_DONT_FOLLOW);
    require(wd_sym >= 0, "IN_DONT_FOLLOW watches symlink itself");
    long wd_file = raw_inotify_add_watch(fd, file_path, IN_MODIFY);
    require(wd_file >= 0 && wd_file != wd_sym,
            "IN_DONT_FOLLOW watch is distinct from target file watch");

    require(write(reg_fd, "hi", 2) == 2, "write target file");
    read_expected_event(fd, (int)wd_file, IN_MODIFY, NULL,
                        "target file watch receives IN_MODIFY");
    errno = 0;
    require(read(fd, empty_buf, sizeof(empty_buf)) == -1 && errno == EAGAIN,
            "symlink watch with IN_DONT_FOLLOW does not receive target IN_MODIFY");

    require(inotify_rm_watch(fd, (int)wd_sym) == 0, "remove symlink watch");
    read_expected_event(fd, (int)wd_sym, IN_IGNORED, NULL, "symlink watch IN_IGNORED");
    require(inotify_rm_watch(fd, (int)wd_file) == 0, "remove target file watch");
    read_expected_event(fd, (int)wd_file, IN_IGNORED, NULL, "target file watch IN_IGNORED");

    /* IN_ONESHOT delivers one event, emits IN_IGNORED, and removes the watch. */
    long wd_once = raw_inotify_add_watch(fd, sub_dir, IN_CREATE | IN_ONESHOT);
    require(wd_once >= 0, "add watch with IN_ONESHOT");

    a_fd = open(work_a, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(a_fd >= 0, "create first file for IN_ONESHOT");
    require(close(a_fd) == 0, "close first file for IN_ONESHOT");

    int b_fd = open(work_b, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(b_fd >= 0, "create second file for IN_ONESHOT");
    require(close(b_fd) == 0, "close second file for IN_ONESHOT");

    alignas(struct inotify_event) char oneshot_buf[512];
    int saw_create = 0;
    int saw_ignored = 0;
    int event_count = 0;
    for (;;) {
        errno = 0;
        ssize_t n = read(fd, oneshot_buf, sizeof(oneshot_buf));
        if (n == -1 && errno == EAGAIN) {
            break;
        }
        require(n >= (ssize_t)sizeof(struct inotify_event), "read IN_ONESHOT events");
        ssize_t off = 0;
        while (off < n) {
            struct inotify_event *ev = (struct inotify_event *)(oneshot_buf + off);
            require(ev->wd == (int)wd_once, "IN_ONESHOT event wd matches");
            if (event_count == 0) {
                require((ev->mask & IN_CREATE) == IN_CREATE &&
                            ev->len > 0 && strcmp(ev->name, "a.txt") == 0,
                        "IN_ONESHOT first event is IN_CREATE for a.txt");
                saw_create = 1;
            } else if (event_count == 1) {
                require((ev->mask & IN_IGNORED) == IN_IGNORED && ev->len == 0,
                        "IN_ONESHOT second event is IN_IGNORED");
                saw_ignored = 1;
            } else {
                require(0, "IN_ONESHOT must not deliver events after removal");
            }
            event_count++;
            off += (ssize_t)sizeof(struct inotify_event) + (ssize_t)ev->len;
        }
    }
    require(saw_create && saw_ignored && event_count == 2,
            "IN_ONESHOT delivered exactly IN_CREATE then IN_IGNORED");

    errno = 0;
    require(inotify_rm_watch(fd, (int)wd_once) == -1 && errno == EINVAL,
            "IN_ONESHOT watch is already removed");

    require(unlink(work_a) == 0, "unlink oneshot work_a");
    require(unlink(work_b) == 0, "unlink oneshot work_b");
    require(unlink(sym_file) == 0, "unlink sym_file");
    require(unlink(sym_dir) == 0, "unlink sym_dir");
    require(rmdir(sub_dir) == 0, "rmdir subdir");
    require(close(reg_fd) == 0, "close regular file");
    require(unlink(file_path) == 0, "unlink regular file");
    require(close(fd) == 0, "close inotify fd");
}

int main(void)
{
    const char *dir = "/tmp/starry_test_inotify";
    rmdir(dir);
    require(mkdir(dir, 0755) == 0, "mkdir /tmp/starry_test_inotify");

    test_nonblocking_inotify(dir);
    test_blocking_short_read(dir);
    test_add_watch_flags_and_order(dir);

    require(rmdir(dir) == 0, "rmdir /tmp/starry_test_inotify");
    printf("PASS: test-inotify\n");
    return 0;
}
