#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_inotify_init1
#define SYS_inotify_init1 __NR_inotify_init1
#endif
#ifndef SYS_inotify_add_watch
#define SYS_inotify_add_watch __NR_inotify_add_watch
#endif
#ifndef SYS_renameat2
#define SYS_renameat2 __NR_renameat2
#endif
#ifndef RENAME_EXCHANGE
#define RENAME_EXCHANGE (1U << 1)
#endif

#define ARRAY_SIZE(array) (sizeof(array) / sizeof((array)[0]))

static char temporary[] = "/tmp/bugfix-inotify-rename-events-XXXXXX";
static int temporary_created;
static int inside_temporary;
static int monitor_fd = -1;

static void fail(const char *operation, const char *path)
{
    int error = errno;
    fprintf(stderr, "FAIL: %s %s: errno=%d (%s)\n",
            operation, path, error, strerror(error));
    exit(EXIT_FAILURE);
}

static void cleanup(void)
{
    /* Include both sides of each rename so failed assertions also clean up. */
    const char *files[] = {
        "d1/a", "d1/b", "d1/c", "d2/sub2/child", "d1/x", "d2/y",
        "oneshot-a", "oneshot-b", "oneshot-c",
        "d1/hl1", "d1/hl2", "d1/hl3",
        "d1/ov-src", "d1/ov-dst", "d1/ov-os-src", "d1/ov-os-dst",
        "d1/ov-hl-src", "d1/ov-hl-dst", "d1/ov-hl-keep",
    };
    const char *directories[] = {
        "d1/sub", "d2/sub2", "d1/ov-dir-src", "d1/ov-dir-dst", "d1", "d2",
    };
    int failed = 0;

    if (monitor_fd >= 0 && close(monitor_fd) < 0) {
        perror("cleanup close inotify");
        failed = 1;
    }
    if (inside_temporary) {
        for (size_t i = 0; i < ARRAY_SIZE(files); ++i) {
            if (unlink(files[i]) < 0 && errno != ENOENT) {
                perror(files[i]);
                failed = 1;
            }
        }
        for (size_t i = 0; i < ARRAY_SIZE(directories); ++i) {
            if (rmdir(directories[i]) < 0 && errno != ENOENT) {
                perror(directories[i]);
                failed = 1;
            }
        }
        if (chdir("/") < 0) {
            perror("cleanup chdir");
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

static void create_file(const char *path)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    if (fd < 0) {
        fail("create", path);
    }
    if (close(fd) < 0) {
        fail("close", path);
    }
}

static void create_dir(const char *path)
{
    if (mkdir(path, 0700) < 0) {
        fail("mkdir", path);
    }
}

static int add_watch(const char *path, uint32_t mask)
{
    int wd = (int)syscall(SYS_inotify_add_watch, monitor_fd, path, mask);
    if (wd < 0) {
        fail("inotify_add_watch", path);
    }
    return wd;
}

static void rename_path(const char *source, const char *destination)
{
    if (syscall(SYS_renameat2, AT_FDCWD, source, AT_FDCWD, destination, 0U) != 0) {
        fail("renameat2", source);
    }
}

enum cookie_pair { NO_COOKIE, FIRST_PAIR, SECOND_PAIR };

struct expected_event {
    int wd;
    uint32_t mask;
    const char *name;
    enum cookie_pair pair;
};

/* The syscalls enqueue events synchronously. Drain through EAGAIN so missing,
 * repeated and out-of-order events fail regardless of the read boundaries. */
static uint32_t expect_events(const char *operation,
                              const struct expected_event *expected, size_t length)
{
    uint32_t cookies[SECOND_PAIR + 1] = {0};
    size_t index = 0;
    char buffer[4096];

    for (;;) {
        ssize_t count = read(monitor_fd, buffer, sizeof(buffer));
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count < 0 && errno == EAGAIN) {
            break;
        }
        if (count <= 0) {
            if (count == 0) {
                errno = EPROTO;
            }
            fail("read inotify events", operation);
        }

        size_t offset = 0;
        while (offset < (size_t)count) {
            struct inotify_event event;
            size_t remaining = (size_t)count - offset;
            if (remaining < sizeof(event)) {
                errno = EPROTO;
                fail("incomplete event header", operation);
            }
            memcpy(&event, buffer + offset, sizeof(event));
            if (event.len > remaining - sizeof(event)) {
                errno = EPROTO;
                fail("incomplete event name", operation);
            }
            if (index == length) {
                fprintf(stderr, "FAIL: %s: extra event %zu (wd=%d mask=%#" PRIx32 ")\n",
                        operation, index + 1, event.wd, event.mask);
                exit(EXIT_FAILURE);
            }

            const struct expected_event *want = &expected[index];
            const char *name = buffer + offset + sizeof(event);
            size_t name_size = want->name ? strlen(want->name) + 1 : 0;
            int name_matches = want->name
                ? event.len >= name_size && memcmp(name, want->name, name_size) == 0
                : event.len == 0;
            uint32_t *cookie = &cookies[want->pair];
            if (want->pair != NO_COOKIE && *cookie == 0) {
                *cookie = event.cookie;
            }
            if (event.wd != want->wd || event.mask != want->mask || !name_matches
                || event.cookie != *cookie || (want->pair != NO_COOKIE && event.cookie == 0)) {
                fprintf(stderr,
                        "FAIL: %s: event %zu got wd=%d mask=%#" PRIx32
                        " cookie=%" PRIu32 " len=%" PRIu32 " name='%.*s'\n"
                        "  expected wd=%d mask=%#" PRIx32 " cookie pair=%d"
                        " (cookie=%" PRIu32 ") name='%s'\n",
                        operation, index + 1, event.wd, event.mask, event.cookie,
                        event.len, (int)event.len, name, want->wd, want->mask,
                        want->pair, *cookie, want->name ? want->name : "");
                exit(EXIT_FAILURE);
            }
            ++index;
            offset += sizeof(event) + event.len;
        }
    }
    if (index != length) {
        fprintf(stderr, "FAIL: %s: got %zu/%zu events before EAGAIN"
                " (next expected mask=%#" PRIx32 ")\n",
                operation, index, length, expected[index].mask);
        exit(EXIT_FAILURE);
    }
    if (cookies[SECOND_PAIR] != 0 && cookies[FIRST_PAIR] == cookies[SECOND_PAIR]) {
        fprintf(stderr, "FAIL: %s: exchange reused cookie %" PRIu32 "\n",
                operation, cookies[FIRST_PAIR]);
        exit(EXIT_FAILURE);
    }
    return cookies[FIRST_PAIR];
}

static void write_byte(const char *path)
{
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0) {
        fail("open for write", path);
    }
    ssize_t count;
    do {
        count = write(fd, "x", 1);
    } while (count < 0 && errno == EINTR);
    int saved_errno = errno;
    int result = close(fd);
    if (count != 1) {
        errno = count < 0 ? saved_errno : EIO;
        fail("write", path);
    }
    if (result < 0) {
        fail("close", path);
    }
}

static void test_file_renames(int wd_d1)
{
    create_file("d1/a");
    create_file("d1/c");
    int wd_a = add_watch("d1/a", IN_MOVE_SELF | IN_MODIFY);
    int wd_c = add_watch("d1/c", IN_DELETE_SELF | IN_MODIFY);

    rename_path("d1/a", "d1/a");
    expect_events("self rename a -> a", NULL, 0);

    const struct expected_event move[] = {
        {wd_d1, IN_MOVED_FROM, "a", FIRST_PAIR},
        {wd_d1, IN_MOVED_TO, "b", FIRST_PAIR},
        {wd_a, IN_MOVE_SELF, NULL, NO_COOKIE},
    };
    rename_path("d1/a", "d1/b");
    uint32_t move_cookie = expect_events("file rename a -> b", move, ARRAY_SIZE(move));

    const struct expected_event modify[] = {{wd_a, IN_MODIFY, NULL, NO_COOKIE}};
    write_byte("d1/b");
    expect_events("write to renamed file b", modify, ARRAY_SIZE(modify));

    /* The replaced file does not subscribe to IN_ATTRIB. */
    const struct expected_event replace[] = {
        {wd_d1, IN_MOVED_FROM, "b", FIRST_PAIR},
        {wd_d1, IN_MOVED_TO, "c", FIRST_PAIR},
        {wd_a, IN_MOVE_SELF, NULL, NO_COOKIE},
        {wd_c, IN_DELETE_SELF, NULL, NO_COOKIE},
        {wd_c, IN_IGNORED, NULL, NO_COOKIE},
    };
    rename_path("d1/b", "d1/c");
    uint32_t replace_cookie = expect_events("overwrite c", replace, ARRAY_SIZE(replace));
    if (move_cookie == replace_cookie) {
        fprintf(stderr, "FAIL: overwrite c reused cookie %" PRIu32 "\n", move_cookie);
        exit(EXIT_FAILURE);
    }
}

static void test_directory_rename(int wd_d1, int wd_d2)
{
    create_dir("d1/sub");
    int wd_sub = add_watch("d1/sub", IN_MOVE_SELF | IN_CREATE);
    const struct expected_event move[] = {
        {wd_d1, IN_MOVED_FROM | IN_ISDIR, "sub", FIRST_PAIR},
        {wd_d2, IN_MOVED_TO | IN_ISDIR, "sub2", FIRST_PAIR},
        {wd_sub, IN_MOVE_SELF, NULL, NO_COOKIE},
    };
    rename_path("d1/sub", "d2/sub2");
    expect_events("directory rename sub -> sub2", move, ARRAY_SIZE(move));

    const struct expected_event create[] = {{wd_sub, IN_CREATE, "child", NO_COOKIE}};
    create_file("d2/sub2/child");
    expect_events("create child in moved directory", create, ARRAY_SIZE(create));
}

static void test_exchange(int wd_d1, int wd_d2)
{
    create_file("d1/x");
    create_file("d2/y");
    int wd_x = add_watch("d1/x", IN_MOVE_SELF);
    int wd_y = add_watch("d2/y", IN_MOVE_SELF);
    long result = syscall(SYS_renameat2, AT_FDCWD, "d1/x", AT_FDCWD, "d2/y", RENAME_EXCHANGE);
    if (result == -1 && (errno == EINVAL || errno == EOPNOTSUPP)) {
        /* RENAME_EXCHANGE support depends on the backing filesystem. */
        puts("SKIP: RENAME_EXCHANGE unsupported by the filesystem");
        return;
    }
    if (result != 0) {
        fail("renameat2 RENAME_EXCHANGE", "d1/x <-> d2/y");
    }
    const struct expected_event exchange[] = {
        {wd_d1, IN_MOVED_FROM, "x", FIRST_PAIR},
        {wd_d2, IN_MOVED_TO, "y", FIRST_PAIR},
        {wd_x, IN_MOVE_SELF, NULL, NO_COOKIE},
        {wd_d2, IN_MOVED_FROM, "y", SECOND_PAIR},
        {wd_d1, IN_MOVED_TO, "x", SECOND_PAIR},
        {wd_y, IN_MOVE_SELF, NULL, NO_COOKIE},
    };
    expect_events("exchange x and y", exchange, ARRAY_SIZE(exchange));
}

static void test_oneshot(void)
{
    create_file("oneshot-a");
    int wd = add_watch("oneshot-a", IN_MOVE_SELF | IN_ONESHOT);
    const struct expected_event move[] = {
        {wd, IN_MOVE_SELF, NULL, NO_COOKIE},
        {wd, IN_IGNORED, NULL, NO_COOKIE},
    };
    rename_path("oneshot-a", "oneshot-b");
    expect_events("first oneshot rename", move, ARRAY_SIZE(move));
    rename_path("oneshot-b", "oneshot-c");
    expect_events("second oneshot rename", NULL, 0);
}

static void test_hardlink_rename_and_same_inode_noop(int wd_d1)
{
    create_file("d1/hl1");
    if (link("d1/hl1", "d1/hl2") < 0) {
        fail("link", "d1/hl2");
    }
    int wd_hl1 = add_watch("d1/hl1", IN_MOVE_SELF | IN_ATTRIB | IN_DELETE_SELF);

    const struct expected_event rename_link[] = {
        {wd_d1, IN_MOVED_FROM, "hl2", FIRST_PAIR},
        {wd_d1, IN_MOVED_TO, "hl3", FIRST_PAIR},
        {wd_hl1, IN_MOVE_SELF, NULL, NO_COOKIE},
    };
    rename_path("d1/hl2", "d1/hl3");
    expect_events("hardlink rename hl2 -> hl3", rename_link, ARRAY_SIZE(rename_link));

    /* Renaming a hardlink onto another link of the same inode is a no-op. */
    rename_path("d1/hl1", "d1/hl3");
    expect_events("same-inode rename hl1 -> hl3", NULL, 0);

    long result = syscall(SYS_renameat2, AT_FDCWD, "d1/hl1",
                          AT_FDCWD, "d1/hl3", RENAME_EXCHANGE);
    if (result == 0) {
        expect_events("same-inode exchange hl1 <-> hl3", NULL, 0);
    } else if (errno == EINVAL || errno == EOPNOTSUPP) {
        /* RENAME_EXCHANGE support depends on the backing filesystem. */
    } else {
        fail("renameat2 same-inode RENAME_EXCHANGE", "d1/hl1 <-> d1/hl3");
    }
}

static void test_overwrite_attrib_and_hardlink(int wd_d1)
{
    create_file("d1/ov-src");
    create_file("d1/ov-dst");
    int wd_src = add_watch("d1/ov-src", IN_MOVE_SELF);
    int wd_dst = add_watch("d1/ov-dst", IN_ATTRIB | IN_DELETE_SELF);

    const struct expected_event overwrite[] = {
        {wd_d1, IN_MOVED_FROM, "ov-src", FIRST_PAIR},
        {wd_d1, IN_MOVED_TO, "ov-dst", FIRST_PAIR},
        {wd_dst, IN_ATTRIB, NULL, NO_COOKIE},
        {wd_src, IN_MOVE_SELF, NULL, NO_COOKIE},
        {wd_dst, IN_DELETE_SELF, NULL, NO_COOKIE},
        {wd_dst, IN_IGNORED, NULL, NO_COOKIE},
    };
    rename_path("d1/ov-src", "d1/ov-dst");
    expect_events("overwrite regular file", overwrite, ARRAY_SIZE(overwrite));

    create_file("d1/ov-os-src");
    create_file("d1/ov-os-dst");
    int wd_os = add_watch("d1/ov-os-dst", IN_ATTRIB | IN_DELETE_SELF | IN_ONESHOT);

    const struct expected_event overwrite_oneshot[] = {
        {wd_d1, IN_MOVED_FROM, "ov-os-src", FIRST_PAIR},
        {wd_d1, IN_MOVED_TO, "ov-os-dst", FIRST_PAIR},
        {wd_os, IN_ATTRIB, NULL, NO_COOKIE},
        {wd_os, IN_IGNORED, NULL, NO_COOKIE},
    };
    rename_path("d1/ov-os-src", "d1/ov-os-dst");
    expect_events("overwrite oneshot target", overwrite_oneshot, ARRAY_SIZE(overwrite_oneshot));

    create_file("d1/ov-hl-src");
    create_file("d1/ov-hl-dst");
    if (link("d1/ov-hl-dst", "d1/ov-hl-keep") < 0) {
        fail("link", "d1/ov-hl-keep");
    }
    int wd_hl_src = add_watch("d1/ov-hl-src", IN_MOVE_SELF);
    int wd_hl_dst = add_watch("d1/ov-hl-dst", IN_ATTRIB | IN_MODIFY | IN_DELETE_SELF);

    const struct expected_event overwrite_hardlink[] = {
        {wd_d1, IN_MOVED_FROM, "ov-hl-src", FIRST_PAIR},
        {wd_d1, IN_MOVED_TO, "ov-hl-dst", FIRST_PAIR},
        {wd_hl_dst, IN_ATTRIB, NULL, NO_COOKIE},
        {wd_hl_src, IN_MOVE_SELF, NULL, NO_COOKIE},
    };
    rename_path("d1/ov-hl-src", "d1/ov-hl-dst");
    expect_events("overwrite hardlinked file", overwrite_hardlink,
                  ARRAY_SIZE(overwrite_hardlink));

    const struct expected_event modify[] = {{wd_hl_dst, IN_MODIFY, NULL, NO_COOKIE}};
    write_byte("d1/ov-hl-keep");
    expect_events("modify surviving hardlink", modify, ARRAY_SIZE(modify));
}

static void test_overwrite_directory(int wd_d1)
{
    create_dir("d1/ov-dir-src");
    create_dir("d1/ov-dir-dst");
    int wd_dir_src = add_watch("d1/ov-dir-src", IN_MOVE_SELF);
    int wd_dir_dst = add_watch("d1/ov-dir-dst", IN_ATTRIB | IN_DELETE_SELF);

    const struct expected_event overwrite_dir[] = {
        {wd_d1, IN_MOVED_FROM | IN_ISDIR, "ov-dir-src", FIRST_PAIR},
        {wd_d1, IN_MOVED_TO | IN_ISDIR, "ov-dir-dst", FIRST_PAIR},
        {wd_dir_dst, IN_ATTRIB | IN_ISDIR, NULL, NO_COOKIE},
        {wd_dir_src, IN_MOVE_SELF, NULL, NO_COOKIE},
        {wd_dir_dst, IN_DELETE_SELF, NULL, NO_COOKIE},
        {wd_dir_dst, IN_IGNORED, NULL, NO_COOKIE},
    };
    rename_path("d1/ov-dir-src", "d1/ov-dir-dst");
    expect_events("overwrite directory", overwrite_dir, ARRAY_SIZE(overwrite_dir));
}

int main(void)
{
    if (atexit(cleanup) != 0) {
        fputs("FAIL: register cleanup\n", stderr);
        return EXIT_FAILURE;
    }
    if (mkdtemp(temporary) == NULL) {
        fail("mkdtemp", temporary);
    }
    temporary_created = 1;
    if (chdir(temporary) < 0) {
        fail("chdir", temporary);
    }
    inside_temporary = 1;

    create_dir("d1");
    create_dir("d2");
    monitor_fd = (int)syscall(SYS_inotify_init1, IN_NONBLOCK | IN_CLOEXEC);
    if (monitor_fd < 0) {
        fail("inotify_init1", "");
    }
    int wd_d1 = add_watch("d1", IN_MOVED_FROM | IN_MOVED_TO);
    int wd_d2 = add_watch("d2", IN_MOVED_FROM | IN_MOVED_TO);

    test_file_renames(wd_d1);
    test_directory_rename(wd_d1, wd_d2);
    test_exchange(wd_d1, wd_d2);
    test_oneshot();
    test_hardlink_rename_and_same_inode_noop(wd_d1);
    test_overwrite_attrib_and_hardlink(wd_d1);
    test_overwrite_directory(wd_d1);
    puts("PASS: inotify rename event semantics");
    return EXIT_SUCCESS;
}
