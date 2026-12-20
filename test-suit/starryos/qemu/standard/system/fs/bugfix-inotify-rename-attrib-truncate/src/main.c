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
#include <time.h>
#include <unistd.h>

#ifndef RENAME_EXCHANGE
#define RENAME_EXCHANGE 2u
#endif

static void require(int condition, const char *operation)
{
    if (!condition) {
        fprintf(stderr, "FAIL: %s (errno=%d: %s)\n", operation, errno, strerror(errno));
        exit(1);
    }
}

struct captured_event {
    int wd;
    uint32_t mask;
    uint32_t cookie;
    char name[64];
};

static size_t drain_events(int fd, struct captured_event *out, size_t max_out)
{
    size_t count = 0;
    alignas(struct inotify_event) char buf[2048];

    for (;;) {
        errno = 0;
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n == -1 && errno == EAGAIN) {
            break;
        }
        require(n >= (ssize_t)sizeof(struct inotify_event), "drain inotify events");
        ssize_t off = 0;
        while (off < n) {
            struct inotify_event *ev = (struct inotify_event *)(buf + off);
            require(count < max_out, "captured event buffer capacity");
            out[count].wd = ev->wd;
            out[count].mask = ev->mask;
            out[count].cookie = ev->cookie;
            if (ev->len > 0) {
                snprintf(out[count].name, sizeof(out[count].name), "%s", ev->name);
            } else {
                out[count].name[0] = '\0';
            }
            count++;
            off += (ssize_t)sizeof(struct inotify_event) + (ssize_t)ev->len;
        }
    }
    return count;
}

static void test_metadata_and_truncate_events(const char *dir)
{
    char file_a[256];
    snprintf(file_a, sizeof(file_a), "%s/meta.txt", dir);

    int ffd = open(file_a, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(ffd >= 0, "create meta.txt");
    require(write(ffd, "abcdef", 6) == 6, "write initial data to meta.txt");

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd >= 0, "inotify_init1 for metadata/truncate test");

    int wd_dir = inotify_add_watch(fd, dir, IN_ATTRIB | IN_ACCESS | IN_MODIFY);
    require(wd_dir >= 0, "watch dir for attrib/access/modify");
    int wd_file = inotify_add_watch(fd, file_a, IN_ATTRIB | IN_ACCESS | IN_MODIFY);
    require(wd_file >= 0, "watch meta.txt for attrib/access/modify");

    struct captured_event evs[16];
    size_t n;

    /* 1. chmod emits IN_ATTRIB on both file and parent directory. */
    require(chmod(file_a, 0600) == 0, "chmod meta.txt");
    n = drain_events(fd, evs, 16);
    int saw_dir = 0, saw_file = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_dir && evs[i].mask == IN_ATTRIB && strcmp(evs[i].name, "meta.txt") == 0) {
            saw_dir = 1;
        }
        if (evs[i].wd == wd_file && evs[i].mask == IN_ATTRIB && evs[i].name[0] == '\0') {
            saw_file = 1;
        }
    }
    require(saw_dir && saw_file, "chmod emits IN_ATTRIB on both parent dir and file");

    /* 2. chown emits IN_ATTRIB on both file and parent directory. */
    require(chown(file_a, geteuid(), getegid()) == 0, "chown meta.txt");
    n = drain_events(fd, evs, 16);
    saw_dir = 0;
    saw_file = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_dir && evs[i].mask == IN_ATTRIB && strcmp(evs[i].name, "meta.txt") == 0) {
            saw_dir = 1;
        }
        if (evs[i].wd == wd_file && evs[i].mask == IN_ATTRIB && evs[i].name[0] == '\0') {
            saw_file = 1;
        }
    }
    require(saw_dir && saw_file, "chown emits IN_ATTRIB on both parent dir and file");

    /* 3. utimensat with both atime and mtime emits IN_ATTRIB. */
    struct timespec both_ts[2] = {
        { .tv_sec = 0, .tv_nsec = UTIME_NOW },
        { .tv_sec = 0, .tv_nsec = UTIME_NOW },
    };
    require(utimensat(AT_FDCWD, file_a, both_ts, 0) == 0, "utimensat both times");
    n = drain_events(fd, evs, 16);
    saw_dir = 0;
    saw_file = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_dir && evs[i].mask == IN_ATTRIB && strcmp(evs[i].name, "meta.txt") == 0) {
            saw_dir = 1;
        }
        if (evs[i].wd == wd_file && evs[i].mask == IN_ATTRIB && evs[i].name[0] == '\0') {
            saw_file = 1;
        }
    }
    require(saw_dir && saw_file, "utimensat(both) emits IN_ATTRIB on both parent dir and file");

    /* 4. utimensat with explicit atime-only / mtime-only emits IN_ATTRIB on Linux
     *    when explicit timestamps or UTIME_NOW are set via ATTR_ATIME_SET / ATTR_MTIME_SET.
     *    Verify UTIME_NOW atime-only and mtime-only behavior matches Linux. */
    struct timespec atime_only[2] = {
        { .tv_sec = 0, .tv_nsec = UTIME_NOW },
        { .tv_sec = 0, .tv_nsec = UTIME_OMIT },
    };
    require(utimensat(AT_FDCWD, file_a, atime_only, 0) == 0, "utimensat atime-only");
    n = drain_events(fd, evs, 16);
    saw_dir = 0;
    saw_file = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_dir && (evs[i].mask & (IN_ACCESS | IN_ATTRIB)) != 0 &&
            strcmp(evs[i].name, "meta.txt") == 0) {
            saw_dir = 1;
        }
        if (evs[i].wd == wd_file && (evs[i].mask & (IN_ACCESS | IN_ATTRIB)) != 0 &&
            evs[i].name[0] == '\0') {
            saw_file = 1;
        }
    }
    require(saw_dir && saw_file, "utimensat(atime-only) notifies parent dir and file");

    /* 5. truncate and ftruncate emit IN_MODIFY on both file and parent directory. */
    require(truncate(file_a, 4) == 0, "truncate meta.txt");
    n = drain_events(fd, evs, 16);
    saw_dir = 0;
    saw_file = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_dir && evs[i].mask == IN_MODIFY && strcmp(evs[i].name, "meta.txt") == 0) {
            saw_dir = 1;
        }
        if (evs[i].wd == wd_file && evs[i].mask == IN_MODIFY && evs[i].name[0] == '\0') {
            saw_file = 1;
        }
    }
    require(saw_dir && saw_file, "truncate emits IN_MODIFY on both parent dir and file");

    require(ftruncate(ffd, 2) == 0, "ftruncate meta.txt");
    n = drain_events(fd, evs, 16);
    saw_dir = 0;
    saw_file = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_dir && evs[i].mask == IN_MODIFY && strcmp(evs[i].name, "meta.txt") == 0) {
            saw_dir = 1;
        }
        if (evs[i].wd == wd_file && evs[i].mask == IN_MODIFY && evs[i].name[0] == '\0') {
            saw_file = 1;
        }
    }
    require(saw_dir && saw_file, "ftruncate emits IN_MODIFY on both parent dir and file");

    require(close(ffd) == 0, "close meta.txt");
    require(unlink(file_a) == 0, "unlink meta.txt");
    require(close(fd) == 0, "close metadata/truncate inotify fd");
}

static void test_rename_and_exchange_events(const char *dir)
{
    char file_a[256];
    char file_b[256];
    char file_c[256];
    char sub_a[256];
    char sub_b[256];
    char nested_a[272];
    char nested_b[272];
    snprintf(file_a, sizeof(file_a), "%s/orig.txt", dir);
    snprintf(file_b, sizeof(file_b), "%s/moved.txt", dir);
    snprintf(file_c, sizeof(file_c), "%s/other.txt", dir);
    snprintf(sub_a, sizeof(sub_a), "%s/dir_a", dir);
    snprintf(sub_b, sizeof(sub_b), "%s/dir_b", dir);
    snprintf(nested_a, sizeof(nested_a), "%s/dir_a/child.txt", dir);
    snprintf(nested_b, sizeof(nested_b), "%s/dir_b/child.txt", dir);

    int ffd = open(file_a, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(ffd >= 0, "create orig.txt");
    require(close(ffd) == 0, "close orig.txt");

    require(mkdir(sub_a, 0755) == 0, "mkdir dir_a");
    int nfd = open(nested_a, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(nfd >= 0, "create dir_a/child.txt");
    require(close(nfd) == 0, "close dir_a/child.txt");

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd >= 0, "inotify_init1 for rename test");

    int wd_dir = inotify_add_watch(fd, dir, IN_MOVED_FROM | IN_MOVED_TO | IN_ATTRIB | IN_MODIFY);
    require(wd_dir >= 0, "watch dir");
    int wd_file = inotify_add_watch(fd, file_a, IN_MOVE_SELF | IN_ATTRIB | IN_MODIFY);
    require(wd_file >= 0, "watch orig.txt");
    int wd_sub = inotify_add_watch(fd, sub_a, IN_MOVE_SELF | IN_ATTRIB);
    require(wd_sub >= 0, "watch dir_a");
    int wd_nested = inotify_add_watch(fd, nested_a, IN_ATTRIB | IN_MODIFY);
    require(wd_nested >= 0, "watch dir_a/child.txt");

    struct captured_event evs[32];
    size_t n;

    /* 1. File rename emits IN_MOVED_FROM/IN_MOVED_TO with matching non-zero cookie and IN_MOVE_SELF. */
    require(rename(file_a, file_b) == 0, "rename orig.txt -> moved.txt");
    n = drain_events(fd, evs, 32);
    uint32_t from_cookie = 0;
    uint32_t to_cookie = 0;
    int saw_move_self = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_dir && evs[i].mask == IN_MOVED_FROM &&
            strcmp(evs[i].name, "orig.txt") == 0) {
            from_cookie = evs[i].cookie;
        }
        if (evs[i].wd == wd_dir && evs[i].mask == IN_MOVED_TO &&
            strcmp(evs[i].name, "moved.txt") == 0) {
            to_cookie = evs[i].cookie;
        }
        if (evs[i].wd == wd_file && evs[i].mask == IN_MOVE_SELF &&
            evs[i].cookie == 0 && evs[i].name[0] == '\0') {
            saw_move_self = 1;
        }
    }
    require(from_cookie != 0 && from_cookie == to_cookie,
            "file rename emits matching non-zero cookie for IN_MOVED_FROM and IN_MOVED_TO");
    require(saw_move_self, "file rename emits IN_MOVE_SELF");

    /* File watch continues receiving events via new path after rename. */
    require(chmod(file_b, 0600) == 0, "chmod moved.txt after rename");
    n = drain_events(fd, evs, 32);
    int saw_file_attrib = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_file && evs[i].mask == IN_ATTRIB && evs[i].name[0] == '\0') {
            saw_file_attrib = 1;
        }
    }
    require(saw_file_attrib, "file watch survives rename");

    /* 2. Directory rename sets IN_ISDIR on IN_MOVED_FROM/IN_MOVED_TO, not on IN_MOVE_SELF. */
    require(rename(sub_a, sub_b) == 0, "rename dir_a -> dir_b");
    n = drain_events(fd, evs, 32);
    from_cookie = 0;
    to_cookie = 0;
    saw_move_self = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_dir && evs[i].mask == (IN_MOVED_FROM | IN_ISDIR) &&
            strcmp(evs[i].name, "dir_a") == 0) {
            from_cookie = evs[i].cookie;
        }
        if (evs[i].wd == wd_dir && evs[i].mask == (IN_MOVED_TO | IN_ISDIR) &&
            strcmp(evs[i].name, "dir_b") == 0) {
            to_cookie = evs[i].cookie;
        }
        if (evs[i].wd == wd_sub && evs[i].mask == IN_MOVE_SELF &&
            evs[i].cookie == 0 && evs[i].name[0] == '\0') {
            saw_move_self = 1;
        }
    }
    require(from_cookie != 0 && from_cookie == to_cookie,
            "dir rename emits IN_ISDIR + matching non-zero cookie");
    require(saw_move_self, "dir rename emits IN_MOVE_SELF without IN_ISDIR");

    /* Nested child file watch survives parent directory rename automatically via inode identity. */
    require(chmod(nested_b, 0600) == 0, "chmod dir_b/child.txt after parent dir rename");
    n = drain_events(fd, evs, 32);
    int saw_nested_attrib = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_nested && evs[i].mask == IN_ATTRIB && evs[i].name[0] == '\0') {
            saw_nested_attrib = 1;
        }
    }
    require(saw_nested_attrib, "nested child watch survives parent dir rename");

    /* 3. Overwrite rename emits IN_ATTRIB + IN_DELETE_SELF + IN_IGNORED on replaced target. */
    int cfd = open(file_c, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(cfd >= 0, "create other.txt");
    require(close(cfd) == 0, "close other.txt");
    int wd_other = inotify_add_watch(fd, file_c, IN_ATTRIB | IN_DELETE_SELF);
    require(wd_other >= 0, "watch other.txt");
    drain_events(fd, evs, 32);

    require(rename(file_b, file_c) == 0, "overwrite rename moved.txt -> other.txt");
    n = drain_events(fd, evs, 32);
    from_cookie = 0;
    to_cookie = 0;
    int saw_replaced_attrib = 0;
    int saw_replaced_del = 0;
    int saw_replaced_ign = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_dir && evs[i].mask == IN_MOVED_FROM &&
            strcmp(evs[i].name, "moved.txt") == 0) {
            from_cookie = evs[i].cookie;
        }
        if (evs[i].wd == wd_dir && evs[i].mask == IN_MOVED_TO &&
            strcmp(evs[i].name, "other.txt") == 0) {
            to_cookie = evs[i].cookie;
        }
        if (evs[i].wd == wd_other && evs[i].mask == IN_ATTRIB) {
            saw_replaced_attrib = 1;
        }
        if (evs[i].wd == wd_other && evs[i].mask == IN_DELETE_SELF) {
            saw_replaced_del = 1;
        }
        if (evs[i].wd == wd_other && evs[i].mask == IN_IGNORED) {
            saw_replaced_ign = 1;
        }
    }
    require(from_cookie != 0 && from_cookie == to_cookie,
            "overwrite rename emits matching cookie");
    require(saw_replaced_attrib && saw_replaced_del && saw_replaced_ign,
            "overwrite rename emits IN_ATTRIB, IN_DELETE_SELF, and IN_IGNORED on replaced target");

    /* 4. RENAME_EXCHANGE emits paired cookies for both directions and IN_MOVE_SELF on both files. */
    int afd = open(file_a, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(afd >= 0, "create orig.txt for RENAME_EXCHANGE");
    require(close(afd) == 0, "close orig.txt for RENAME_EXCHANGE");
    int wd_a2 = inotify_add_watch(fd, file_a, IN_MOVE_SELF);
    require(wd_a2 >= 0, "watch orig.txt for RENAME_EXCHANGE");
    drain_events(fd, evs, 32);

    long ex_rc = syscall(SYS_renameat2, AT_FDCWD, file_a, AT_FDCWD, file_c, RENAME_EXCHANGE);
    if (ex_rc == 0) {
        n = drain_events(fd, evs, 32);
        uint32_t from_a = 0, to_c = 0, from_c = 0, to_a = 0;
        int self_a = 0, self_c = 0;
        for (size_t i = 0; i < n; i++) {
            if (evs[i].wd == wd_dir && evs[i].mask == IN_MOVED_FROM &&
                strcmp(evs[i].name, "orig.txt") == 0) {
                from_a = evs[i].cookie;
            }
            if (evs[i].wd == wd_dir && evs[i].mask == IN_MOVED_TO &&
                strcmp(evs[i].name, "other.txt") == 0) {
                to_c = evs[i].cookie;
            }
            if (evs[i].wd == wd_dir && evs[i].mask == IN_MOVED_FROM &&
                strcmp(evs[i].name, "other.txt") == 0) {
                from_c = evs[i].cookie;
            }
            if (evs[i].wd == wd_dir && evs[i].mask == IN_MOVED_TO &&
                strcmp(evs[i].name, "orig.txt") == 0) {
                to_a = evs[i].cookie;
            }
            if (evs[i].wd == wd_a2 && evs[i].mask == IN_MOVE_SELF) {
                self_a = 1;
            }
            if (evs[i].wd == wd_file && evs[i].mask == IN_MOVE_SELF) {
                self_c = 1;
            }
        }
        require(from_a != 0 && from_a == to_c, "RENAME_EXCHANGE pairs orig->other cookie");
        require(from_c != 0 && from_c == to_a, "RENAME_EXCHANGE pairs other->orig cookie");
        require(from_a != from_c, "RENAME_EXCHANGE uses distinct cookies per direction");
        require(self_a && self_c, "RENAME_EXCHANGE emits IN_MOVE_SELF on both files");
    } else {
        require(errno == EINVAL || errno == EOPNOTSUPP || errno == ENOSYS,
                "RENAME_EXCHANGE either succeeds or returns unsupported error");
    }

    require(unlink(file_a) == 0, "unlink orig.txt");
    require(unlink(file_c) == 0, "unlink other.txt");
    require(unlink(nested_b) == 0, "unlink dir_b/child.txt");

    /* 5. Overwriting an empty directory emits IN_ATTRIB|IN_ISDIR, IN_DELETE_SELF (no IN_ISDIR), IN_IGNORED. */
    char dir_src[256];
    char dir_dst[256];
    snprintf(dir_src, sizeof(dir_src), "%s/dir_src", dir);
    snprintf(dir_dst, sizeof(dir_dst), "%s/dir_dst", dir);
    require(mkdir(dir_src, 0755) == 0, "mkdir dir_src for dir overwrite rename");
    require(mkdir(dir_dst, 0755) == 0, "mkdir dir_dst for dir overwrite rename");
    int wd_dst_dir = inotify_add_watch(fd, dir_dst, IN_ATTRIB | IN_DELETE_SELF);
    require(wd_dst_dir >= 0, "watch empty dir_dst");
    drain_events(fd, evs, 32);

    require(rename(dir_src, dir_dst) == 0, "overwrite rename dir_src -> empty dir_dst");
    n = drain_events(fd, evs, 32);
    int dst_step = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd != wd_dst_dir) {
            continue;
        }
        require(evs[i].name[0] == '\0', "replaced dir event has no filename");
        if (dst_step == 0) {
            require(evs[i].mask == (IN_ATTRIB | IN_ISDIR),
                    "replaced empty dir first emits IN_ATTRIB | IN_ISDIR");
            dst_step = 1;
        } else if (dst_step == 1) {
            require(evs[i].mask == IN_DELETE_SELF,
                    "replaced empty dir next emits IN_DELETE_SELF without IN_ISDIR");
            dst_step = 2;
        } else if (dst_step == 2) {
            require(evs[i].mask == IN_IGNORED, "replaced empty dir finally emits IN_IGNORED");
            dst_step = 3;
        } else {
            require(0, "unexpected extra event on replaced empty dir");
        }
    }
    require(dst_step == 3, "replaced empty dir emitted IN_ATTRIB|IN_ISDIR -> IN_DELETE_SELF -> IN_IGNORED");

    /* 6. rmdir on a watched directory emits IN_DELETE_SELF without IN_ISDIR followed by IN_IGNORED. */
    int wd_sub_del = inotify_add_watch(fd, sub_b, IN_DELETE_SELF);
    require(wd_sub_del >= 0, "watch dir_b for IN_DELETE_SELF");
    drain_events(fd, evs, 32);
    require(rmdir(sub_b) == 0, "rmdir dir_b");
    n = drain_events(fd, evs, 32);
    int del_step = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd != wd_sub_del) {
            continue;
        }
        if (del_step == 0) {
            require(evs[i].mask == IN_DELETE_SELF,
                    "rmdir emits IN_DELETE_SELF without IN_ISDIR");
            del_step = 1;
        } else if (del_step == 1) {
            require(evs[i].mask == IN_IGNORED, "rmdir emits IN_IGNORED after IN_DELETE_SELF");
            del_step = 2;
        } else {
            require(0, "unexpected extra event on rmdir");
        }
    }
    require(del_step == 2, "rmdir emitted IN_DELETE_SELF -> IN_IGNORED");

    /* 7. Unlinking one hardlink while another remains emits IN_ATTRIB without removing watch. */
    char hl_a[256];
    char hl_b[256];
    snprintf(hl_a, sizeof(hl_a), "%s/hl_a.txt", dir);
    snprintf(hl_b, sizeof(hl_b), "%s/hl_b.txt", dir);
    int hfd = open(hl_a, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(hfd >= 0, "create hl_a.txt");
    require(close(hfd) == 0, "close hl_a.txt");
    require(link(hl_a, hl_b) == 0, "link hl_a.txt -> hl_b.txt");
    int wd_hl = inotify_add_watch(fd, hl_a, IN_ATTRIB | IN_DELETE_SELF);
    require(wd_hl >= 0, "watch hl_a.txt");
    drain_events(fd, evs, 32);

    require(unlink(hl_a) == 0, "unlink first hardlink hl_a.txt");
    n = drain_events(fd, evs, 32);
    int saw_hl_attrib = 0;
    for (size_t i = 0; i < n; i++) {
        if (evs[i].wd == wd_hl) {
            require(evs[i].mask == IN_ATTRIB,
                    "non-final hardlink unlink emits IN_ATTRIB only");
            saw_hl_attrib = 1;
        }
    }
    require(saw_hl_attrib, "non-final hardlink unlink emitted IN_ATTRIB");
    require(unlink(hl_b) == 0, "unlink final hardlink hl_b.txt");
    require(rmdir(dir_dst) == 0, "rmdir dir_dst");
    require(close(fd) == 0, "close rename inotify fd");
}

int main(void)
{
    const char *dir = "/tmp/starry_bugfix_inotify_rename_attrib_truncate";
    require(mkdir(dir, 0755) == 0, "mkdir test dir");

    test_metadata_and_truncate_events(dir);
    test_rename_and_exchange_events(dir);

    require(rmdir(dir) == 0, "rmdir test dir");
    printf("PASS: bugfix-inotify-rename-attrib-truncate\n");
    return 0;
}
