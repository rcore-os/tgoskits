#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

/* Older libc headers may omit the names even when the kernel supports them. */
#ifndef SYS_inotify_init1
#define SYS_inotify_init1 __NR_inotify_init1
#endif
#ifndef SYS_inotify_add_watch
#define SYS_inotify_add_watch __NR_inotify_add_watch
#endif
#ifndef SYS_inotify_rm_watch
#define SYS_inotify_rm_watch __NR_inotify_rm_watch
#endif
#ifndef IN_MASK_CREATE
#define IN_MASK_CREATE 0x10000000U
#endif
#ifndef IN_EXCL_UNLINK
#define IN_EXCL_UNLINK 0x04000000U
#endif

static char temporary[] = "/tmp/bugfix-inotify-add-watch-flags-XXXXXX";
static char file_path[256];
static char dir_path[256];
static char link_path[256];
static char rmdir_sub_path[256];
static char io_file_path[256];
static char hardlink_a_path[256];
static char hardlink_b_path[256];
static char unlinked_path[256];
static char excl_dir_path[256];
static char excl_sub_path[256];
static char excl_sub2_path[256];
static char excl_sub3_path[256];
static char excl_hl1_path[256];
static char excl_hl2_path[256];
static char perm_readable_path[256];
static char perm_secret_path[256];
static char perm_locked_dir_path[256];
static char perm_locked_file_path[256];
static int monitor_fd = -1;
static int ordinary_fd = -1;
static int excl_plain_fd = -1;
static int excl_watch_fd = -1;
static int excl_file_fd = -1;
static int excl_open_fd = -1;
static int temporary_created;

static void fail(const char *operation)
{
    fprintf(stderr, "FAIL: %s: errno=%d (%s)\n", operation, errno,
            strerror(errno));
    exit(EXIT_FAILURE);
}

static void require(int condition, const char *operation)
{
    if (!condition) {
        errno = EPROTO;
        fail(operation);
    }
}

static void cleanup(void)
{
    int failed = 0;

    if (monitor_fd >= 0 && close(monitor_fd) < 0) {
        failed = 1;
    }
    if (ordinary_fd >= 0 && close(ordinary_fd) < 0) {
        failed = 1;
    }
    if (excl_plain_fd >= 0 && close(excl_plain_fd) < 0) {
        failed = 1;
    }
    if (excl_watch_fd >= 0 && close(excl_watch_fd) < 0) {
        failed = 1;
    }
    if (excl_file_fd >= 0 && close(excl_file_fd) < 0) {
        failed = 1;
    }
    if (excl_open_fd >= 0 && close(excl_open_fd) < 0) {
        failed = 1;
    }
    const char *paths[] = {
        link_path,        file_path,       io_file_path,    hardlink_a_path,
        hardlink_b_path,  unlinked_path,   excl_sub_path,   excl_sub2_path,
        excl_sub3_path,   excl_hl1_path,   excl_hl2_path,   perm_readable_path,
        perm_secret_path, perm_locked_file_path,
    };
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); ++i) {
        if (paths[i][0] && unlink(paths[i]) < 0 && errno != ENOENT) {
            perror("cleanup unlink");
            failed = 1;
        }
    }
    const char *dirs[] = {
        rmdir_sub_path, dir_path, excl_dir_path, perm_locked_dir_path,
    };
    for (size_t i = 0; i < sizeof(dirs) / sizeof(dirs[0]); ++i) {
        if (dirs[i][0] && rmdir(dirs[i]) < 0 && errno != ENOENT) {
            perror("cleanup directory");
            failed = 1;
        }
    }
    if (temporary_created && rmdir(temporary) < 0) {
        perror("cleanup temporary directory");
        failed = 1;
    }
    if (failed) {
        _Exit(EXIT_FAILURE);
    }
}

static void make_path(char *buffer, size_t size, const char *name)
{
    int length = snprintf(buffer, size, "%s/%s", temporary, name);
    require(length >= 0 && (size_t)length < size, "temporary path fits");
}

static int new_inotify_fd(void)
{
    int fd = (int)syscall(SYS_inotify_init1, IN_NONBLOCK | IN_CLOEXEC);
    if (fd < 0) {
        fail("inotify_init1");
    }
    return fd;
}

static void new_monitor(void)
{
    if (monitor_fd >= 0) {
        int old_fd = monitor_fd;
        monitor_fd = -1;
        if (close(old_fd) < 0) {
            fail("close previous inotify instance");
        }
    }
    monitor_fd = new_inotify_fd();
}

static int add_watch_fd(int fd, const char *path, uint32_t mask)
{
    int wd = (int)syscall(SYS_inotify_add_watch, fd, path, mask);
    if (wd < 0) {
        fail("inotify_add_watch");
    }
    return wd;
}

static int add_watch(const char *path, uint32_t mask)
{
    return add_watch_fd(monitor_fd, path, mask);
}

static void expect_error(int fd, const char *path, uint32_t mask,
                         int expected, const char *operation)
{
    errno = 0;
    long result = syscall(SYS_inotify_add_watch, fd, path, mask);
    int actual = errno;
    if (result != -1 || actual != expected) {
        fprintf(stderr, "FAIL: %s: result=%ld errno=%d, expected -1/%d\n",
                operation, result, actual, expected);
        exit(EXIT_FAILURE);
    }
}

static void remove_watch(int wd)
{
    if (syscall(SYS_inotify_rm_watch, monitor_fd, wd) < 0) {
        fail("inotify_rm_watch");
    }
}

/* These filesystem operations enqueue inotify events synchronously. Drain to
 * EAGAIN, checking the whole queue so unexpected events cannot pass unnoticed. */
static void expect_events(int wd, uint32_t expected, const char *operation)
{
    char buffer[4096];
    uint32_t observed = 0;

    for (;;) {
        ssize_t count = read(monitor_fd, buffer, sizeof(buffer));
        if (count < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN) {
                break;
            }
            fail("read inotify events");
        }
        require(count > 0, "inotify read must not return EOF");
        size_t offset = 0;
        while (offset < (size_t)count) {
            struct inotify_event event;
            require((size_t)count - offset >= sizeof(event), "complete event header");
            memcpy(&event, buffer + offset, sizeof(event));
            require(event.len <= (size_t)count - offset - sizeof(event),
                    "complete event name");
            require(event.wd == wd, "event watch descriptor");
            require(event.len == 0, "self event has no child name");
            require((event.mask & ~expected) == 0, operation);
            observed |= event.mask;
            offset += sizeof(event) + event.len;
        }
    }
    if (observed != expected) {
        fprintf(stderr, "FAIL: %s: events=%#x expected=%#x\n",
                operation, (unsigned)observed, (unsigned)expected);
        exit(EXIT_FAILURE);
    }
}

struct expected_event {
    int wd;
    uint32_t mask;
    const char *name;
};

static void expect_fd_event_seq(int fd,
                                const struct expected_event *expected,
                                size_t expected_count, const char *operation)
{
    char buffer[4096];
    size_t index = 0;

    for (;;) {
        ssize_t count = read(fd, buffer, sizeof(buffer));
        if (count < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN) {
                break;
            }
            fail("read inotify events");
        }
        require(count > 0, "inotify read must not return EOF");
        size_t offset = 0;
        while (offset < (size_t)count) {
            struct inotify_event event;
            require((size_t)count - offset >= sizeof(event), "complete event header");
            memcpy(&event, buffer + offset, sizeof(event));
            require(event.len <= (size_t)count - offset - sizeof(event),
                    "complete event name");

            const char *event_name = "";
            if (event.len > 0) {
                event_name = buffer + offset + sizeof(event);
                require(memchr(event_name, '\0', event.len) != NULL,
                        "event name is terminated");
            }
            if (index == expected_count) {
                fprintf(stderr,
                        "FAIL: %s: extra event wd=%d mask=%#x name=%s\n",
                        operation, event.wd, (unsigned)event.mask,
                        event.len > 0 ? event_name : "");
                exit(EXIT_FAILURE);
            }
            int name_matches = expected[index].name[0] == '\0'
                ? event.len == 0
                : (event.len > 0 && strcmp(event_name, expected[index].name) == 0);
            if (event.wd != expected[index].wd || event.mask != expected[index].mask
                || !name_matches) {
                fprintf(stderr,
                        "FAIL: %s: event %zu got wd=%d mask=%#x name=%s, "
                        "expected wd=%d mask=%#x name=%s\n",
                        operation, index + 1, event.wd, (unsigned)event.mask,
                        event.len > 0 ? event_name : "", expected[index].wd,
                        (unsigned)expected[index].mask, expected[index].name);
                exit(EXIT_FAILURE);
            }
            ++index;
            offset += sizeof(event) + event.len;
        }
    }
    if (index != expected_count) {
        fprintf(stderr, "FAIL: %s: got %zu/%zu events before EAGAIN\n",
                operation, index, expected_count);
        exit(EXIT_FAILURE);
    }
}

static void expect_fd_event_set(int fd,
                                const struct expected_event *expected,
                                size_t expected_count, const char *operation)
{
    char buffer[4096];
    unsigned char matched[16];

    require(expected_count <= sizeof(matched), "expected event count fits");
    memset(matched, 0, expected_count);
    size_t observed_count = 0;

    for (;;) {
        ssize_t count = read(fd, buffer, sizeof(buffer));
        if (count < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN) {
                break;
            }
            fail("read inotify events");
        }
        require(count > 0, "inotify read must not return EOF");
        size_t offset = 0;
        while (offset < (size_t)count) {
            struct inotify_event event;
            require((size_t)count - offset >= sizeof(event), "complete event header");
            memcpy(&event, buffer + offset, sizeof(event));
            require(event.len <= (size_t)count - offset - sizeof(event),
                    "complete event name");

            const char *event_name = "";
            if (event.len > 0) {
                event_name = buffer + offset + sizeof(event);
                require(memchr(event_name, '\0', event.len) != NULL,
                        "event name is terminated");
            }

            size_t i = 0;
            for (; i < expected_count; ++i) {
                if (matched[i] || expected[i].wd != event.wd
                    || expected[i].mask != event.mask) {
                    continue;
                }
                int name_matches;
                if (expected[i].name[0] == '\0') {
                    name_matches = event.len == 0;
                } else {
                    name_matches =
                        event.len > 0 && strcmp(event_name, expected[i].name) == 0;
                }
                if (name_matches) {
                    matched[i] = 1;
                    break;
                }
            }
            if (i == expected_count) {
                fprintf(stderr,
                        "FAIL: %s: unexpected event wd=%d mask=%#x name=%s\n",
                        operation, event.wd, (unsigned)event.mask,
                        event.len > 0 ? event_name : "");
                exit(EXIT_FAILURE);
            }
            ++observed_count;
            offset += sizeof(event) + event.len;
        }
    }
    require(observed_count == expected_count, operation);
}

static void expect_event_set(const struct expected_event *expected,
                             size_t expected_count, const char *operation)
{
    expect_fd_event_set(monitor_fd, expected, expected_count, operation);
}

static void expect_no_events(int fd, const char *operation)
{
    expect_fd_event_set(fd, NULL, 0, operation);
}

static void write_and_close_path(const char *path, int flags,
                                 const char *operation)
{
    int fd = open(path, flags, 0600);
    if (fd < 0) {
        fail(operation);
    }
    ssize_t count;
    do {
        count = write(fd, "x", 1);
    } while (count < 0 && errno == EINTR);
    int saved_errno = errno;
    int result = close(fd);
    if (count != 1) {
        errno = count < 0 ? saved_errno : EIO;
        fail(operation);
    }
    if (result < 0) {
        fail(operation);
    }
}

static void write_and_close(void)
{
    int fd = open(file_path, O_WRONLY | O_CLOEXEC);
    if (fd < 0) {
        fail("open file for write");
    }
    ssize_t count;
    do {
        count = write(fd, "x", 1);
    } while (count < 0 && errno == EINTR);
    int saved_errno = errno;
    int result = close(fd);
    if (count != 1) {
        errno = count < 0 ? saved_errno : EIO;
        fail("write file");
    }
    if (result < 0) {
        fail("close written file");
    }
}

static void test_error_order(void)
{
    const uint32_t conflicting = IN_MODIFY | IN_MASK_ADD | IN_MASK_CREATE;

    new_monitor();
    expect_error(-1, dir_path, 0, EINVAL, "empty mask before bad fd");
    expect_error(-1, dir_path, conflicting, EBADF, "bad fd before conflicting flags");
    expect_error(ordinary_fd, "/no/such/path", IN_MODIFY, EINVAL,
                 "non-inotify fd before path lookup");
    expect_error(monitor_fd, "/no/such/path", conflicting, EINVAL,
                 "conflicting flags before path lookup");
    expect_error(monitor_fd, dir_path, 0x00400000U, EINVAL,
                 "unknown-only mask");
    expect_error(monitor_fd, file_path, IN_MODIFY | 0x00400000U, EINVAL,
                 "mixed valid and unknown mask bits");
}

static void test_path_flags_and_dir_lifecycle(void)
{
    new_monitor();
    expect_error(monitor_fd, file_path, IN_ONLYDIR | IN_MODIFY, ENOTDIR,
                 "IN_ONLYDIR rejects regular file");
    int wd = add_watch(dir_path, IN_ONLYDIR | IN_MODIFY);
    remove_watch(wd);
    expect_events(wd, IN_IGNORED, "remove directory watch");

    wd = add_watch(link_path, IN_ONLYDIR | IN_MODIFY);
    remove_watch(wd);
    expect_events(wd, IN_IGNORED, "remove followed symlink watch");
    expect_error(monitor_fd, link_path, IN_ONLYDIR | IN_DONT_FOLLOW | IN_MODIFY,
                 ENOTDIR, "IN_ONLYDIR rejects unfollowed symlink");

    wd = add_watch(link_path, IN_DONT_FOLLOW | IN_DELETE_SELF);
    if (unlink(link_path) < 0) {
        fail("unlink watched symlink");
    }
    expect_events(wd, IN_DELETE_SELF | IN_IGNORED, "watch symlink itself");
    struct stat target;
    if (stat(dir_path, &target) < 0) {
        fail("stat surviving symlink target");
    }
    require(S_ISDIR(target.st_mode), "symlink target remains a directory");

    /* Directory mkdir/rmdir: IN_DELETE_SELF must not include IN_ISDIR or IN_ATTRIB. */
    new_monitor();
    int wparent = add_watch(temporary, IN_CREATE | IN_DELETE | IN_MODIFY | IN_CLOSE_WRITE);
    if (mkdir(rmdir_sub_path, 0700) < 0) {
        fail("mkdir rmdir_sub");
    }
    const struct expected_event dir_create[] = {
        { .wd = wparent, .mask = IN_CREATE | IN_ISDIR, .name = "rmdir_sub" },
    };
    expect_fd_event_seq(monitor_fd, dir_create, 1, "mkdir emits IN_CREATE|IN_ISDIR");

    int wsub = add_watch(rmdir_sub_path, IN_ATTRIB | IN_DELETE_SELF);
    if (rmdir(rmdir_sub_path) < 0) {
        fail("rmdir watched directory");
    }
    const struct expected_event dir_delete[] = {
        { .wd = wsub, .mask = IN_DELETE_SELF, .name = "" },
        { .wd = wsub, .mask = IN_IGNORED, .name = "" },
        { .wd = wparent, .mask = IN_DELETE | IN_ISDIR, .name = "rmdir_sub" },
    };
    expect_fd_event_seq(monitor_fd, dir_delete, 3,
                        "rmdir emits IN_DELETE_SELF without IN_ISDIR");
    errno = 0;
    require(syscall(SYS_inotify_rm_watch, monitor_fd, wsub) == -1
                && errno == EINVAL,
            "removed directory watch descriptor is invalid");

    /* Verify openat(O_CREAT), writev, and close/close_range location notifications. */
    int io_fd = open(io_file_path, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0600);
    if (io_fd < 0) {
        fail("open io_file");
    }
    const struct expected_event file_create[] = {
        { .wd = wparent, .mask = IN_CREATE, .name = "io_file" },
    };
    expect_fd_event_seq(monitor_fd, file_create, 1, "open(O_CREAT) emits IN_CREATE");

    int wio = add_watch(io_file_path, IN_MODIFY | IN_CLOSE_WRITE);
    char part1[] = "ab";
    char part2[] = "cd";
    struct iovec iov[2] = {
        { .iov_base = part1, .iov_len = 2 },
        { .iov_base = part2, .iov_len = 2 },
    };
    if (writev(io_fd, iov, 2) != 4) {
        fail("writev io_file");
    }
    const struct expected_event writev_events[] = {
        { .wd = wio, .mask = IN_MODIFY, .name = "" },
        { .wd = wparent, .mask = IN_MODIFY, .name = "io_file" },
    };
    expect_event_set(writev_events, 2, "writev emits IN_MODIFY");

#ifdef SYS_close_range
    if (syscall(SYS_close_range, (unsigned)io_fd, (unsigned)io_fd, 0U) < 0) {
        if (errno != ENOSYS) {
            fail("close_range io_file");
        }
        if (close(io_fd) < 0) {
            fail("close io_file fallback");
        }
    }
#else
    if (close(io_fd) < 0) {
        fail("close io_file");
    }
#endif
    const struct expected_event close_events[] = {
        { .wd = wio, .mask = IN_CLOSE_WRITE, .name = "" },
        { .wd = wparent, .mask = IN_CLOSE_WRITE, .name = "io_file" },
    };
    expect_event_set(close_events, 2, "close_range emits IN_CLOSE_WRITE");
    if (unlink(io_file_path) < 0) {
        fail("unlink io_file");
    }
}

static void test_mask_updates(void)
{
    new_monitor();
    int wd = add_watch(file_path, IN_MASK_CREATE | IN_MODIFY);
    expect_error(monitor_fd, file_path, IN_MASK_CREATE | IN_CLOSE_WRITE,
                 EEXIST, "IN_MASK_CREATE rejects existing watch");
    require(add_watch(file_path, IN_MASK_ADD | IN_CLOSE_WRITE) == wd,
            "IN_MASK_ADD preserves wd");
    write_and_close();
    expect_events(wd, IN_MODIFY | IN_CLOSE_WRITE, "IN_MASK_ADD preserves old bits");

    require(add_watch(file_path, IN_CLOSE_WRITE) == wd, "replacement preserves wd");
    write_and_close();
    expect_events(wd, IN_CLOSE_WRITE, "replacement removes IN_MODIFY");
    remove_watch(wd);
    expect_events(wd, IN_IGNORED, "remove updated watch");
}

static void test_oneshot(void)
{
    new_monitor();
    int wd = add_watch(file_path, IN_MODIFY | IN_ONESHOT);
    write_and_close();
    expect_events(wd, IN_MODIFY | IN_IGNORED, "oneshot delivers modify and ignored");
    write_and_close();
    expect_events(wd, 0, "oneshot produces no events after removal");
}

static void test_hardlink_lifecycle(void)
{
    write_and_close_path(hardlink_a_path,
                         O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC,
                         "create first hard link");
    if (link(hardlink_a_path, hardlink_b_path) < 0) {
        fail("create second hard link");
    }

    new_monitor();
    int wdir = add_watch(temporary, IN_DELETE | IN_MODIFY);
    int wa = add_watch(hardlink_a_path,
                       IN_MODIFY | IN_ATTRIB | IN_DELETE_SELF);
    expect_error(monitor_fd, hardlink_b_path, IN_MASK_CREATE | IN_MODIFY,
                 EEXIST, "IN_MASK_CREATE across hard links");

    if (unlink(hardlink_a_path) < 0) {
        fail("unlink first hard link");
    }
    const struct expected_event first_unlink_events[] = {
        { .wd = wa, .mask = IN_ATTRIB, .name = "" },
        { .wd = wdir, .mask = IN_DELETE, .name = "hardlink_a" },
    };
    expect_event_set(first_unlink_events,
                     sizeof(first_unlink_events) / sizeof(first_unlink_events[0]),
                     "unlink first hard link keeps the inode watch alive");

    write_and_close_path(hardlink_b_path, O_WRONLY | O_APPEND | O_CLOEXEC,
                         "write surviving hard link");
    const struct expected_event surviving_write_events[] = {
        { .wd = wa, .mask = IN_MODIFY, .name = "" },
        { .wd = wdir, .mask = IN_MODIFY, .name = "hardlink_b" },
    };
    expect_event_set(
        surviving_write_events,
        sizeof(surviving_write_events) / sizeof(surviving_write_events[0]),
        "inode watch remains attached to surviving hard link");

    require(add_watch(hardlink_b_path, IN_MASK_ADD | IN_CLOSE_WRITE) == wa,
            "IN_MASK_ADD across hard links preserves wd");
    write_and_close_path(hardlink_b_path, O_WRONLY | O_APPEND | O_CLOEXEC,
                         "write hard link after IN_MASK_ADD");
    const struct expected_event mask_add_write_events[] = {
        { .wd = wa, .mask = IN_MODIFY, .name = "" },
        { .wd = wa, .mask = IN_CLOSE_WRITE, .name = "" },
        { .wd = wdir, .mask = IN_MODIFY, .name = "hardlink_b" },
    };
    expect_event_set(
        mask_add_write_events,
        sizeof(mask_add_write_events) / sizeof(mask_add_write_events[0]),
        "IN_MASK_ADD across hard links adds close-write events");

    if (unlink(hardlink_b_path) < 0) {
        fail("unlink last hard link");
    }
    const struct expected_event last_unlink_events[] = {
        { .wd = wa, .mask = IN_ATTRIB, .name = "" },
        { .wd = wa, .mask = IN_DELETE_SELF, .name = "" },
        { .wd = wa, .mask = IN_IGNORED, .name = "" },
        { .wd = wdir, .mask = IN_DELETE, .name = "hardlink_b" },
    };
    expect_event_set(last_unlink_events,
                     sizeof(last_unlink_events) / sizeof(last_unlink_events[0]),
                     "unlink last hard link destroys the watch");

    errno = 0;
    require(syscall(SYS_inotify_rm_watch, monitor_fd, wa) == -1
                && errno == EINVAL,
            "removed watch descriptor is unknown");
}

static void test_memfd_no_panic(void)
{
#ifdef SYS_memfd_create
    new_monitor();
    int wdir = add_watch(temporary, IN_MODIFY | IN_CLOSE_WRITE);
    int fd = (int)syscall(SYS_memfd_create, "inotify_memfd", 0);
    if (fd < 0) {
        fail("memfd_create");
    }
    ssize_t count;
    do {
        count = write(fd, "x", 1);
    } while (count < 0 && errno == EINTR);
    int saved_errno = errno;
    int result = close(fd);
    if (count != 1) {
        errno = count < 0 ? saved_errno : EIO;
        fail("write memfd");
    }
    if (result < 0) {
        fail("close memfd");
    }
    expect_events(wdir, 0, "memfd write produces no events");
#else
    (void)0;
#endif
}

static void test_unlinked_open_file_write(void)
{
    int old_fd =
        open(unlinked_path, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0600);
    if (old_fd < 0) {
        fail("create unlinked test file");
    }
    if (unlink(unlinked_path) < 0) {
        fail("unlink open test file");
    }
    int recreated_fd =
        open(unlinked_path, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0600);
    if (recreated_fd < 0) {
        fail("recreate unlinked test file");
    }
    if (close(recreated_fd) < 0) {
        fail("close recreated test file");
    }

    new_monitor();
    int wfile = add_watch(unlinked_path, IN_MODIFY | IN_CLOSE_WRITE);

    ssize_t count;
    do {
        count = write(old_fd, "x", 1);
    } while (count < 0 && errno == EINTR);
    int saved_errno = errno;
    int result = close(old_fd);
    if (count != 1) {
        errno = count < 0 ? saved_errno : EIO;
        fail("write unlinked open file");
    }
    if (result < 0) {
        fail("close unlinked open file");
    }
    expect_events(wfile, 0,
                  "unlinked open file write does not notify recreated inode");

    write_and_close_path(unlinked_path, O_WRONLY | O_CLOEXEC,
                         "write recreated file");
    expect_events(wfile, IN_MODIFY | IN_CLOSE_WRITE,
                  "recreated file delivers modify and close-write");
    if (unlink(unlinked_path) < 0) {
        fail("unlink recreated file");
    }
}

static int open_excl_entry(const char *path, const char *operation)
{
    int fd = open(path, O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    if (fd < 0) {
        fail(operation);
    }
    return fd;
}

static void write_and_close_open_fd(int *fd, const char *operation)
{
    ssize_t count;
    do {
        count = write(*fd, "x", 1);
    } while (count < 0 && errno == EINTR);
    int saved_errno = errno;
    int result = close(*fd);
    *fd = -1;
    if (count != 1) {
        errno = count < 0 ? saved_errno : EIO;
        fail(operation);
    }
    if (result < 0) {
        fail(operation);
    }
}

static void test_excl_unlink(void)
{
    if (mkdir(excl_dir_path, 0700) < 0) {
        fail("create exclusive directory");
    }

    excl_plain_fd = new_inotify_fd();
    excl_watch_fd = new_inotify_fd();
    int wd_plain = add_watch_fd(excl_plain_fd, excl_dir_path,
                                IN_DELETE | IN_MODIFY | IN_CLOSE_WRITE);
    int wd_excl = add_watch_fd(
        excl_watch_fd, excl_dir_path,
        IN_DELETE | IN_MODIFY | IN_CLOSE_WRITE | IN_EXCL_UNLINK);

    excl_open_fd = open_excl_entry(excl_sub_path, "create sub");
    if (unlink(excl_sub_path) < 0) {
        fail("unlink sub");
    }
    const struct expected_event sub_delete_plain[] = {
        { .wd = wd_plain, .mask = IN_DELETE, .name = "sub" },
    };
    const struct expected_event sub_delete_excl[] = {
        { .wd = wd_excl, .mask = IN_DELETE, .name = "sub" },
    };
    expect_fd_event_set(excl_plain_fd, sub_delete_plain, 1,
                        "plain watch receives delete for unlinked sub");
    expect_fd_event_set(excl_watch_fd, sub_delete_excl, 1,
                        "excl watch receives delete for unlinked sub");

    write_and_close_open_fd(&excl_open_fd, "write and close unlinked sub");
    const struct expected_event sub_write_plain[] = {
        { .wd = wd_plain, .mask = IN_MODIFY, .name = "sub" },
        { .wd = wd_plain, .mask = IN_CLOSE_WRITE, .name = "sub" },
    };
    expect_fd_event_set(excl_plain_fd, sub_write_plain, 2,
                        "plain watch receives unlinked write events");
    expect_no_events(excl_watch_fd,
                     "excl watch suppresses unlinked write events");

    int replaced_wd = add_watch_fd(excl_watch_fd, excl_dir_path,
                                   IN_DELETE | IN_MODIFY | IN_CLOSE_WRITE);
    require(replaced_wd == wd_excl, "mask replacement preserves wd");

    excl_open_fd = open_excl_entry(excl_sub2_path, "create sub2");
    if (unlink(excl_sub2_path) < 0) {
        fail("unlink sub2");
    }
    const struct expected_event sub2_delete[] = {
        { .wd = wd_excl, .mask = IN_DELETE, .name = "sub2" },
    };
    expect_fd_event_set(excl_watch_fd, sub2_delete, 1,
                        "replaced watch receives unlink delete");
    write_and_close_open_fd(&excl_open_fd, "write and close unlinked sub2");
    const struct expected_event sub2_write[] = {
        { .wd = wd_excl, .mask = IN_MODIFY, .name = "sub2" },
        { .wd = wd_excl, .mask = IN_CLOSE_WRITE, .name = "sub2" },
    };
    expect_fd_event_set(excl_watch_fd, sub2_write, 2,
                        "replacement clears IN_EXCL_UNLINK");

    int added_wd = add_watch_fd(excl_watch_fd, excl_dir_path,
                                IN_MASK_ADD | IN_EXCL_UNLINK);
    require(added_wd == wd_excl, "IN_MASK_ADD preserves wd");

    excl_open_fd = open_excl_entry(excl_sub3_path, "create sub3");
    if (unlink(excl_sub3_path) < 0) {
        fail("unlink sub3");
    }
    const struct expected_event sub3_delete[] = {
        { .wd = wd_excl, .mask = IN_DELETE, .name = "sub3" },
    };
    expect_fd_event_set(excl_watch_fd, sub3_delete, 1,
                        "IN_MASK_ADD preserves event bits");
    write_and_close_open_fd(&excl_open_fd, "write and close unlinked sub3");
    expect_no_events(excl_watch_fd, "IN_MASK_ADD enables IN_EXCL_UNLINK");

    excl_open_fd = open_excl_entry(excl_hl1_path, "create hl1");
    if (link(excl_hl1_path, excl_hl2_path) < 0) {
        fail("create hl2");
    }
    excl_file_fd = new_inotify_fd();
    int wd_file = add_watch_fd(excl_file_fd, excl_hl1_path,
                               IN_MODIFY | IN_CLOSE_WRITE | IN_EXCL_UNLINK);

    if (unlink(excl_hl1_path) < 0) {
        fail("unlink hl1");
    }
    const struct expected_event hl1_delete[] = {
        { .wd = wd_excl, .mask = IN_DELETE, .name = "hl1" },
    };
    expect_fd_event_set(excl_watch_fd, hl1_delete, 1,
                        "directory watch receives hl1 delete");

    write_and_close_open_fd(&excl_open_fd, "write and close unlinked hl1");
    expect_no_events(excl_watch_fd,
                     "directory watch suppresses unlinked hl1 write");
    expect_no_events(excl_file_fd,
                     "direct watch suppresses unlinked hl1 write");

    excl_open_fd = open(excl_hl2_path, O_WRONLY | O_CLOEXEC);
    if (excl_open_fd < 0) {
        fail("open hl2");
    }
    write_and_close_open_fd(&excl_open_fd, "write and close hl2");
    const struct expected_event hl2_write[] = {
        { .wd = wd_file, .mask = IN_MODIFY, .name = "" },
        { .wd = wd_file, .mask = IN_CLOSE_WRITE, .name = "" },
    };
    expect_fd_event_set(excl_file_fd, hl2_write, 2,
                        "direct watch receives surviving hard link events");
}

static void permission_child_checks(void)
{
    if (setuid(1000) < 0) {
        perror("permission child setuid");
        _exit(EXIT_FAILURE);
    }

    int fd = (int)syscall(SYS_inotify_init1, IN_NONBLOCK | IN_CLOEXEC);
    if (fd < 0) {
        perror("permission child inotify_init1");
        _exit(EXIT_FAILURE);
    }

    int wd = (int)syscall(SYS_inotify_add_watch, fd, perm_readable_path,
                          IN_MODIFY);
    if (wd < 0) {
        fprintf(stderr,
                "FAIL: readable target must be watchable: errno=%d (%s)\n",
                errno, strerror(errno));
        _exit(EXIT_FAILURE);
    }

    /* IN_ONLYDIR must reject a regular file with ENOTDIR before MAY_READ. */
    errno = 0;
    long result = syscall(SYS_inotify_add_watch, fd, perm_secret_path,
                          IN_ONLYDIR | IN_MODIFY);
    int error = errno;
    if (result != -1 || error != ENOTDIR) {
        fprintf(stderr,
                "FAIL: IN_ONLYDIR on unreadable file must fail with ENOTDIR: "
                "result=%ld errno=%d\n",
                result, error);
        _exit(EXIT_FAILURE);
    }

    errno = 0;
    result =
        syscall(SYS_inotify_add_watch, fd, perm_secret_path, IN_MODIFY);
    error = errno;
    if (result != -1 || error != EACCES) {
        fprintf(stderr,
                "FAIL: unreadable target must fail with EACCES: result=%ld "
                "errno=%d\n",
                result, error);
        _exit(EXIT_FAILURE);
    }

    errno = 0;
    result = syscall(SYS_inotify_add_watch, fd, perm_locked_file_path,
                     IN_MODIFY);
    error = errno;
    if (result != -1 || error != EACCES) {
        fprintf(stderr,
                "FAIL: unsearchable parent must fail with EACCES: result=%ld "
                "errno=%d\n",
                result, error);
        _exit(EXIT_FAILURE);
    }

    if (close(fd) < 0) {
        perror("permission child close inotify");
        _exit(EXIT_FAILURE);
    }
    _exit(EXIT_SUCCESS);
}

static void test_permission_checks(void)
{
    /* Only root can drop to an unprivileged uid for the check. */
    if (geteuid() != 0) {
        return;
    }

    int fd = open(perm_readable_path,
                  O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0644);
    if (fd < 0 || close(fd) < 0) {
        fail("create readable permission fixture");
    }
    fd = open(perm_secret_path,
              O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0000);
    if (fd < 0 || close(fd) < 0) {
        fail("create unreadable permission fixture");
    }
    if (mkdir(perm_locked_dir_path, 0700) < 0) {
        fail("create unsearchable permission directory");
    }
    fd = open(perm_locked_file_path,
              O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0644);
    if (fd < 0 || close(fd) < 0) {
        fail("create locked permission fixture");
    }
    if (chmod(temporary, 0755) < 0) {
        fail("make temporary directory searchable");
    }

    pid_t pid = fork();
    if (pid < 0) {
        fail("fork permission child");
    }
    if (pid == 0) {
        permission_child_checks();
    }

    int status = 0;
    pid_t waited;
    do {
        waited = waitpid(pid, &status, 0);
    } while (waited < 0 && errno == EINTR);
    int wait_error = errno;
    if (chmod(temporary, 0700) < 0) {
        fail("restore temporary directory mode");
    }
    if (waited < 0) {
        errno = wait_error;
        fail("wait for permission child");
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: permission child status=%d\n", status);
        exit(EXIT_FAILURE);
    }
}

int main(void)
{
    if (atexit(cleanup) != 0) {
        fail("register cleanup");
    }
    if (mkdtemp(temporary) == NULL) {
        fail("mkdtemp");
    }
    temporary_created = 1;
    make_path(file_path, sizeof(file_path), "file");
    make_path(dir_path, sizeof(dir_path), "directory");
    make_path(link_path, sizeof(link_path), "symlink");
    make_path(rmdir_sub_path, sizeof(rmdir_sub_path), "rmdir_sub");
    make_path(io_file_path, sizeof(io_file_path), "io_file");
    make_path(hardlink_a_path, sizeof(hardlink_a_path), "hardlink_a");
    make_path(hardlink_b_path, sizeof(hardlink_b_path), "hardlink_b");
    make_path(unlinked_path, sizeof(unlinked_path), "unlinked");
    make_path(excl_dir_path, sizeof(excl_dir_path), "excl_dir");
    make_path(excl_sub_path, sizeof(excl_sub_path), "excl_dir/sub");
    make_path(excl_sub2_path, sizeof(excl_sub2_path), "excl_dir/sub2");
    make_path(excl_sub3_path, sizeof(excl_sub3_path), "excl_dir/sub3");
    make_path(excl_hl1_path, sizeof(excl_hl1_path), "excl_dir/hl1");
    make_path(excl_hl2_path, sizeof(excl_hl2_path), "excl_dir/hl2");
    make_path(perm_readable_path, sizeof(perm_readable_path), "perm_readable");
    make_path(perm_secret_path, sizeof(perm_secret_path), "perm_secret");
    make_path(perm_locked_dir_path, sizeof(perm_locked_dir_path), "perm_locked");
    make_path(perm_locked_file_path, sizeof(perm_locked_file_path),
              "perm_locked/file");
    ordinary_fd = open(file_path, O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    if (ordinary_fd < 0) {
        fail("create regular file");
    }
    if (mkdir(dir_path, 0700) < 0 || symlink(dir_path, link_path) < 0) {
        fail("create directory and symlink");
    }

    test_error_order();
    test_path_flags_and_dir_lifecycle();
    test_mask_updates();
    test_oneshot();
    test_hardlink_lifecycle();
    test_memfd_no_panic();
    test_unlinked_open_file_write();
    test_excl_unlink();
    test_permission_checks();
    puts("PASS: inotify_add_watch flags, error ordering and event semantics");
    return EXIT_SUCCESS;
}
