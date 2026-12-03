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
#include <unistd.h>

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

int main(void)
{
    const char *dir = "/tmp/starry_test_inotify";
    rmdir(dir);
    require(mkdir(dir, 0755) == 0, "mkdir /tmp/starry_test_inotify");

    test_nonblocking_inotify(dir);
    test_blocking_short_read(dir);

    require(rmdir(dir) == 0, "rmdir /tmp/starry_test_inotify");
    printf("PASS: test-inotify\n");
    return 0;
}
