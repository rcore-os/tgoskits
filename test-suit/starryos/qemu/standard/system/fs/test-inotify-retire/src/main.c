#include "test_framework.h"

#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

/* Masks from linux/inotify.h, spelled out so the probe does not depend on the
 * libc header shipping them. */
#define IN_CREATE 0x00000100u
#define IN_DELETE 0x00000200u
#define IN_DELETE_SELF 0x00000400u
#define IN_MODIFY 0x00000002u
#define IN_IGNORED 0x00008000u

#define EVENT_HDR 16

struct starry_inotify_event {
    int32_t wd;
    uint32_t mask;
    uint32_t cookie;
    uint32_t len;
};

struct seen_event {
    int32_t wd;
    uint32_t mask;
    char name[64];
};

static const char *const FILE_PATH = "/tmp/starry_inotify_retire_file";
static const char *const DIR_PATH = "/tmp/starry_inotify_retire_dir";
static const char *const DIR_CHILD = "/tmp/starry_inotify_retire_dir/child";

static int new_inotify(void)
{
    return (int)syscall(SYS_inotify_init1, O_NONBLOCK);
}

static int add_watch(int fd, const char *path, uint32_t mask)
{
    return (int)syscall(SYS_inotify_add_watch, fd, path, mask);
}

static int rm_watch(int fd, int wd)
{
    return (int)syscall(SYS_inotify_rm_watch, fd, wd);
}

static int create_file(const char *path)
{
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0) {
        return -1;
    }
    ssize_t written = write(fd, "x", 1);
    close(fd);
    return written == 1 ? 0 : -1;
}

static void wait_readable(int fd)
{
    struct pollfd pfd;
    pfd.fd = fd;
    pfd.events = POLLIN;
    pfd.revents = 0;
    (void)poll(&pfd, 1, 2000);
}

static int collect(int fd, struct seen_event *out, int max)
{
    char buf[4096];
    ssize_t total = read(fd, buf, sizeof(buf));
    if (total <= 0) {
        return 0;
    }

    int count = 0;
    ssize_t off = 0;
    while (off + EVENT_HDR <= total && count < max) {
        struct starry_inotify_event header;
        memcpy(&header, buf + off, EVENT_HDR);

        out[count].wd = header.wd;
        out[count].mask = header.mask;
        out[count].name[0] = '\0';

        ssize_t name_off = off + EVENT_HDR;
        if (header.len > 0 && name_off < total) {
            size_t copy = header.len;
            if (copy > sizeof(out[count].name) - 1) {
                copy = sizeof(out[count].name) - 1;
            }
            if (name_off + (ssize_t)copy > total) {
                copy = (size_t)(total - name_off);
            }
            memcpy(out[count].name, buf + name_off, copy);
            out[count].name[copy] = '\0';
        }
        count++;
        off = name_off + (ssize_t)header.len;
    }
    return count;
}

static int has_event(const struct seen_event *events, int count, uint32_t mask,
                     int32_t wd)
{
    for (int i = 0; i < count; i++) {
        if (events[i].wd == wd && (events[i].mask & mask) != 0) {
            return 1;
        }
    }
    return 0;
}

static int has_named_event(const struct seen_event *events, int count,
                           uint32_t mask, int32_t wd, const char *name)
{
    for (int i = 0; i < count; i++) {
        if (events[i].wd == wd && (events[i].mask & mask) != 0 &&
            strcmp(events[i].name, name) == 0) {
            return 1;
        }
    }
    return 0;
}

int main(void)
{
    struct seen_event events[16];
    int fd;
    int wd;
    int count;
    int first;
    int second;

    TEST_START("inotify watch retirement on unlink");

    unlink(FILE_PATH);
    rmdir(DIR_PATH);

    /* A watch that did not request IN_DELETE_SELF must still learn that the
     * object is gone: Linux retires the watch and queues IN_IGNORED. */
    CHECK_RET(create_file(FILE_PATH), 0, "create watched file");
    fd = new_inotify();
    CHECK(fd >= 0, "inotify_init1 accepts O_NONBLOCK");
    wd = add_watch(fd, FILE_PATH, IN_MODIFY);
    CHECK(wd >= 0, "add a watch that only requests IN_MODIFY");
    CHECK_RET(unlink(FILE_PATH), 0, "unlink the watched file");
    wait_readable(fd);
    count = collect(fd, events, 16);
    CHECK(has_event(events, count, IN_IGNORED, wd),
          "unlink queues IN_IGNORED without IN_DELETE_SELF being requested");
    CHECK_RET(close(fd), 0, "close inotify instance");

    /* With IN_DELETE_SELF requested, Linux queues IN_DELETE_SELF then
     * IN_IGNORED for the same watch descriptor. */
    unlink(FILE_PATH);
    CHECK_RET(create_file(FILE_PATH), 0, "recreate watched file");
    fd = new_inotify();
    CHECK(fd >= 0, "second inotify instance");
    wd = add_watch(fd, FILE_PATH, IN_MODIFY | IN_DELETE_SELF);
    CHECK(wd >= 0, "add a watch that also requests IN_DELETE_SELF");
    CHECK_RET(unlink(FILE_PATH), 0, "unlink file watched with IN_DELETE_SELF");
    wait_readable(fd);
    count = collect(fd, events, 16);
    CHECK(has_event(events, count, IN_DELETE_SELF, wd),
          "unlink queues IN_DELETE_SELF for the watched object");
    CHECK(has_event(events, count, IN_IGNORED, wd),
          "unlink queues IN_IGNORED after IN_DELETE_SELF");
    CHECK_RET(close(fd), 0, "close second inotify instance");

    /* A watch on the parent directory is not retired when a child disappears,
     * and the child's name must be reported in the event. */
    CHECK_RET(mkdir(DIR_PATH, 0755), 0, "create watched directory");
    fd = new_inotify();
    CHECK(fd >= 0, "third inotify instance");
    wd = add_watch(fd, DIR_PATH, IN_CREATE | IN_DELETE);
    CHECK(wd >= 0, "watch the directory for IN_CREATE and IN_DELETE");

    CHECK_RET(create_file(DIR_CHILD), 0, "create a child inside the directory");
    wait_readable(fd);
    count = collect(fd, events, 16);
    CHECK(has_named_event(events, count, IN_CREATE, wd, "child"),
          "IN_CREATE reports the child name");

    CHECK_RET(unlink(DIR_CHILD), 0, "remove the child");
    wait_readable(fd);
    count = collect(fd, events, 16);
    CHECK(has_named_event(events, count, IN_DELETE, wd, "child"),
          "IN_DELETE reports the child name");
    CHECK(!has_event(events, count, IN_IGNORED, wd),
          "removing a child does not retire the directory watch");

    /* The directory watch keeps working after the child is removed. */
    CHECK_RET(create_file(DIR_CHILD), 0, "recreate the child");
    wait_readable(fd);
    count = collect(fd, events, 16);
    CHECK(has_named_event(events, count, IN_CREATE, wd, "child"),
          "directory watch still reports IN_CREATE after a child was removed");
    unlink(DIR_CHILD);
    count = collect(fd, events, 16);

    /* Adding the same path twice must reuse the existing watch descriptor and
     * replace the requested mask. */
    second = add_watch(fd, DIR_PATH, IN_DELETE | IN_MODIFY);
    CHECK(second == wd, "duplicate add_watch returns the same descriptor");

    /* An explicit removal retires the watch too. */
    CHECK_RET(rm_watch(fd, wd), 0, "inotify_rm_watch removes the directory watch");
    wait_readable(fd);
    count = collect(fd, events, 16);
    CHECK(has_event(events, count, IN_IGNORED, wd),
          "inotify_rm_watch queues IN_IGNORED");
    CHECK_ERR(rm_watch(fd, wd), EINVAL,
              "inotify_rm_watch rejects an already retired descriptor");
    CHECK_RET(close(fd), 0, "close third inotify instance");

    /* Argument validation. */
    fd = new_inotify();
    CHECK(fd >= 0, "fourth inotify instance");
    CHECK_ERR(add_watch(fd, "/tmp/starry_inotify_missing_path", IN_MODIFY), ENOENT,
              "add_watch reports ENOENT for a missing path");
    CHECK_ERR(add_watch(fd, DIR_PATH, 0), EINVAL,
              "add_watch rejects an empty event mask");
    first = add_watch(fd, DIR_PATH, IN_CREATE);
    CHECK(first >= 0, "add_watch on the directory again");
    CHECK_RET(rm_watch(fd, first), 0, "retire the probe watch");
    CHECK_RET(close(fd), 0, "close fourth inotify instance");

    rmdir(DIR_PATH);
    unlink(FILE_PATH);
    TEST_DONE();
}
