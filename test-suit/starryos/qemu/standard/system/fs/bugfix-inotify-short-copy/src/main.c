// bugfix-inotify-short-copy: an inotify read whose event copy straddles into
// a PROT_NONE page must report EFAULT and still consume the faulting event.
//
// Linux fs/notify/inotify/inotify_user.c:273-275 destroys the taken event
// unconditionally right after copy_event_to_user (取出即消费), and the return
// rule at :296-297 lets -EFAULT override a completed prefix.  A retry
// therefore reports the NEXT event only: the torn one is gone, never
// replayed.  The old implementation kept it queued and re-delivered it.
#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/uio.h>
#include <unistd.h>

static int fail(const char *what, long got, int err)
{
    fprintf(stderr, "%s: got %ld (errno=%d)\n", what, got, err);
    return EXIT_FAILURE;
}

int main(void)
{
    long page = sysconf(_SC_PAGESIZE);
    char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (area == MAP_FAILED)
        return fail("mmap", -1, errno);
    if (mprotect(area + page, (size_t)page, PROT_NONE) != 0)
        return fail("mprotect", -1, errno);

    char dir[] = "/tmp/inotify-short-copy-XXXXXX";
    if (!mkdtemp(dir))
        return fail("mkdtemp", -1, errno);
    char f1[512], f2[512];
    snprintf(f1, sizeof f1, "%s/aaa", dir);
    snprintf(f2, sizeof f2, "%s/bbb", dir);

    int fd = inotify_init1(IN_NONBLOCK);
    if (fd < 0)
        return fail("inotify_init1", -1, errno);
    if (inotify_add_watch(fd, dir, IN_CREATE) < 0)
        return fail("inotify_add_watch", -1, errno);

    int c1 = open(f1, O_CREAT | O_WRONLY, 0600);
    int c2 = open(f2, O_CREAT | O_WRONLY, 0600);
    if (c1 < 0 || c2 < 0)
        return fail("create", -1, errno);
    close(c1);
    close(c2);

    // Two IN_CREATE events are queued ("aaa" then "bbb").  Reading with only
    // four writable bytes before the PROT_NONE page tears the first event
    // copy: the read must report -1/EFAULT after consuming that event.
    char *end = area + page - 4;
    errno = 0;
    ssize_t ret = read(fd, end, 4096);
    int ret_err = errno;
    if (ret != -1 || ret_err != EFAULT)
        return fail("torn event must report -1/EFAULT", ret, ret_err);

    // The retry must deliver exactly one event, "bbb": the torn "aaa" event
    // is consumed (Linux destroys it) and must never replay.
    char buf[4096];
    errno = 0;
    ssize_t got = read(fd, buf, sizeof buf);
    int got_err = errno;
    if (got < (ssize_t)sizeof(struct inotify_event))
        return fail("retry must deliver the next event", got, got_err);

    int events = 0;
    const char *name = NULL;
    for (ssize_t off = 0; off + (ssize_t)sizeof(struct inotify_event) <= got;) {
        const struct inotify_event *ev =
            (const struct inotify_event *)(buf + off);
        events++;
        if (ev->len > 0)
            name = ev->name;
        off += (ssize_t)sizeof(struct inotify_event) + ev->len;
    }
    if (events != 1)
        return fail("retry must deliver exactly 1 event (no replay)", events,
                    got_err);
    if (!name || strcmp(name, "bbb") != 0)
        return fail("replayed/wrong event name", events, 0);

    // The vectored entry point (readv) follows the same rule: an iovec
    // straddling into the PROT_NONE page tears the copy, reports -1/EFAULT
    // and consumes the faulting event (Linux inotify_read uses one copy
    // path for both entries).
    char f3[512], f4[512];
    snprintf(f3, sizeof f3, "%s/ccc", dir);
    snprintf(f4, sizeof f4, "%s/ddd", dir);
    int c3 = open(f3, O_CREAT | O_WRONLY, 0600);
    int c4 = open(f4, O_CREAT | O_WRONLY, 0600);
    if (c3 < 0 || c4 < 0)
        return fail("create", -1, errno);
    close(c3);
    close(c4);

    struct iovec iov[2];
    iov[0].iov_base = area + page - 2;
    iov[0].iov_len = 2;
    iov[1].iov_base = area + page;
    iov[1].iov_len = 4096;
    errno = 0;
    ret = readv(fd, iov, 2);
    ret_err = errno;
    if (ret != -1 || ret_err != EFAULT)
        return fail("torn readv event must report -1/EFAULT", ret, ret_err);

    char buf2[4096];
    struct iovec clean_iov;
    clean_iov.iov_base = buf2;
    clean_iov.iov_len = sizeof buf2;
    errno = 0;
    got = readv(fd, &clean_iov, 1);
    got_err = errno;
    if (got < (ssize_t)sizeof(struct inotify_event))
        return fail("readv retry must deliver the next event", got, got_err);

    events = 0;
    name = NULL;
    for (ssize_t off = 0; off + (ssize_t)sizeof(struct inotify_event) <= got;) {
        const struct inotify_event *ev =
            (const struct inotify_event *)(buf2 + off);
        events++;
        if (ev->len > 0)
            name = ev->name;
        off += (ssize_t)sizeof(struct inotify_event) + ev->len;
    }
    if (events != 1)
        return fail("readv retry must deliver exactly 1 event (no replay)",
                    events, got_err);
    if (!name || strcmp(name, "ddd") != 0)
        return fail("readv replayed/wrong event name", events, 0);

    puts("bugfix-inotify-short-copy: PASS");
    return EXIT_SUCCESS;
}
