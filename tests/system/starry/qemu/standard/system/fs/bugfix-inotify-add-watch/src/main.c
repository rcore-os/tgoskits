#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdalign.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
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

static void assert_no_events(int fd, const char *label)
{
    alignas(struct inotify_event) char buf[256];
    errno = 0;
    require(read(fd, buf, sizeof(buf)) == -1 && errno == EAGAIN, label);
}

static void read_exact_sequence(int fd, const int *expected_wds, const uint32_t *expected_masks,
                                const char *const *expected_names, int expected_count,
                                const char *label)
{
    alignas(struct inotify_event) char buf[1024];
    int idx = 0;
    for (;;) {
        errno = 0;
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n == -1 && errno == EAGAIN) {
            break;
        }
        require(n >= (ssize_t)sizeof(struct inotify_event), label);
        ssize_t off = 0;
        while (off < n) {
            require(idx < expected_count, "no unexpected extra inotify event");
            struct inotify_event *ev = (struct inotify_event *)(buf + off);
            require(ev->wd == expected_wds[idx], "sequence event wd matches");
            require(ev->mask == expected_masks[idx], "sequence event exact mask matches");
            if (expected_names[idx] != NULL) {
                require(ev->len > 0 && strcmp(ev->name, expected_names[idx]) == 0,
                        "sequence event name matches");
            } else {
                require(ev->len == 0, "sequence event has no filename");
            }
            idx++;
            off += (ssize_t)sizeof(struct inotify_event) + (ssize_t)ev->len;
        }
    }
    require(idx == expected_count, label);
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

static void test_excl_unlink(const char *dir)
{
    char excl_dir[256];
    char target_path[272];
    snprintf(excl_dir, sizeof(excl_dir), "%s/excl", dir);
    snprintf(target_path, sizeof(target_path), "%s/excl/unlinked.txt", dir);

    require(mkdir(excl_dir, 0755) == 0, "mkdir excl_dir");

    int fd_excl = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    int fd_incl = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd_excl >= 0 && fd_incl >= 0, "inotify_init1 for IN_EXCL_UNLINK test");

    long wd_excl = raw_inotify_add_watch(
        fd_excl, excl_dir, IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE | IN_EXCL_UNLINK);
    long wd_incl = raw_inotify_add_watch(
        fd_incl, excl_dir, IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE);
    require(wd_excl >= 0 && wd_incl >= 0, "add directory watches for IN_EXCL_UNLINK test");

    int file_fd = open(target_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(file_fd >= 0, "create file for IN_EXCL_UNLINK test");
    require(unlink(target_path) == 0, "unlink open file for IN_EXCL_UNLINK test");

    /* Both watches observe the unlink itself (IN_DELETE). */
    read_expected_event(fd_excl, (int)wd_excl, IN_DELETE, "unlinked.txt",
                        "IN_EXCL_UNLINK watch still receives IN_DELETE");
    read_expected_event(fd_incl, (int)wd_incl, IN_DELETE, "unlinked.txt",
                        "normal watch receives IN_DELETE");

    /* Subsequent write and close on the unlinked fd must be suppressed by IN_EXCL_UNLINK. */
    require(write(file_fd, "after-unlink", 12) == 12, "write to unlinked fd");
    require(close(file_fd) == 0, "close unlinked fd");

    alignas(struct inotify_event) char buf[512];
    errno = 0;
    require(read(fd_excl, buf, sizeof(buf)) == -1 && errno == EAGAIN,
            "IN_EXCL_UNLINK suppresses IN_MODIFY and IN_CLOSE_WRITE on unlinked child");

    int saw_modify = 0;
    int saw_close_write = 0;
    for (;;) {
        errno = 0;
        ssize_t n = read(fd_incl, buf, sizeof(buf));
        if (n == -1 && errno == EAGAIN) {
            break;
        }
        require(n >= (ssize_t)sizeof(struct inotify_event), "read unlinked events without IN_EXCL_UNLINK");
        ssize_t off = 0;
        while (off < n) {
            struct inotify_event *ev = (struct inotify_event *)(buf + off);
            require(ev->wd == (int)wd_incl, "normal watch wd matches");
            if ((ev->mask & IN_MODIFY) && ev->len > 0 && strcmp(ev->name, "unlinked.txt") == 0) {
                saw_modify = 1;
            }
            if ((ev->mask & IN_CLOSE_WRITE) && ev->len > 0 && strcmp(ev->name, "unlinked.txt") == 0) {
                saw_close_write = 1;
            }
            off += (ssize_t)sizeof(struct inotify_event) + (ssize_t)ev->len;
        }
    }
    require(saw_modify && saw_close_write,
            "watch without IN_EXCL_UNLINK still receives IN_MODIFY and IN_CLOSE_WRITE");

    /* Updating without IN_MASK_ADD clears IN_EXCL_UNLINK; IN_MASK_ADD preserves it. */
    require(raw_inotify_add_watch(fd_excl, excl_dir, IN_MODIFY | IN_CLOSE_WRITE) == wd_excl,
            "replace watch clears IN_EXCL_UNLINK");
    file_fd = open(target_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(file_fd >= 0, "recreate file after clearing IN_EXCL_UNLINK");
    require(unlink(target_path) == 0, "unlink recreated file");
    require(write(file_fd, "now-visible", 11) == 11, "write after clearing IN_EXCL_UNLINK");
    require(close(file_fd) == 0, "close after clearing IN_EXCL_UNLINK");
    read_expected_event(fd_excl, (int)wd_excl, IN_MODIFY, "unlinked.txt",
                        "replacing watch without IN_EXCL_UNLINK re-enables unlinked events");

    /* Self-file watch with IN_EXCL_UNLINK suppresses IN_MODIFY/IN_CLOSE_WRITE after unlink,
     * while still delivering IN_DELETE_SELF and IN_IGNORED when the last open fd closes. */
    char self_path[272];
    snprintf(self_path, sizeof(self_path), "%s/excl/self_unlinked.txt", dir);
    int self_file_fd = open(self_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(self_file_fd >= 0, "create file for self IN_EXCL_UNLINK test");

    int fd_self_excl = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    int fd_self_incl = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd_self_excl >= 0 && fd_self_incl >= 0, "inotify_init1 for self IN_EXCL_UNLINK test");

    long wd_self_excl = raw_inotify_add_watch(
        fd_self_excl, self_path, IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE_SELF | IN_EXCL_UNLINK);
    long wd_self_incl = raw_inotify_add_watch(
        fd_self_incl, self_path, IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE_SELF);
    require(wd_self_excl >= 0 && wd_self_incl >= 0,
            "add self file watches for IN_EXCL_UNLINK test");

    require(unlink(self_path) == 0, "unlink self-watched file");
    require(write(self_file_fd, "self-after-unlink", 17) == 17, "write unlinked self-watched file");
    assert_no_events(fd_self_excl,
                     "self watch with IN_EXCL_UNLINK suppresses IN_MODIFY after unlink");
    read_expected_event(fd_self_incl, (int)wd_self_incl, IN_MODIFY, NULL,
                        "self watch without IN_EXCL_UNLINK still receives IN_MODIFY after unlink");

    require(close(self_file_fd) == 0, "close unlinked self-watched file");
    {
        int expected_wds[2] = { (int)wd_self_excl, (int)wd_self_excl };
        uint32_t expected_masks[2] = { IN_DELETE_SELF, IN_IGNORED };
        const char *expected_names[2] = { NULL, NULL };
        read_exact_sequence(
            fd_self_excl, expected_wds, expected_masks, expected_names, 2,
            "self watch with IN_EXCL_UNLINK suppresses IN_CLOSE_WRITE and emits IN_DELETE_SELF -> IN_IGNORED");
    }
    {
        int expected_wds[3] = { (int)wd_self_incl, (int)wd_self_incl, (int)wd_self_incl };
        uint32_t expected_masks[3] = { IN_CLOSE_WRITE, IN_DELETE_SELF, IN_IGNORED };
        const char *expected_names[3] = { NULL, NULL, NULL };
        read_exact_sequence(
            fd_self_incl, expected_wds, expected_masks, expected_names, 3,
            "self watch without IN_EXCL_UNLINK emits IN_CLOSE_WRITE -> IN_DELETE_SELF -> IN_IGNORED");
    }
    require(close(fd_self_excl) == 0, "close fd_self_excl");
    require(close(fd_self_incl) == 0, "close fd_self_incl");

    require(close(fd_excl) == 0, "close fd_excl");
    require(close(fd_incl) == 0, "close fd_incl");
    require(rmdir(excl_dir) == 0, "rmdir excl_dir");
}

static void test_may_read_permission(const char *dir)
{
    char perm_dir[256];
    char secret_file[272];
    char public_file[272];
    char secret_dir[272];
    snprintf(perm_dir, sizeof(perm_dir), "%s/perm", dir);
    snprintf(secret_file, sizeof(secret_file), "%s/perm/secret.txt", dir);
    snprintf(public_file, sizeof(public_file), "%s/perm/public.txt", dir);
    snprintf(secret_dir, sizeof(secret_dir), "%s/perm/secret_dir", dir);

    require(chmod(dir, 0755) == 0, "chmod parent dir 0755");
    require(mkdir(perm_dir, 0755) == 0, "mkdir perm_dir 0755");
    int sfd = open(secret_file, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0200);
    require(sfd >= 0, "create write-only secret_file");
    require(chmod(secret_file, 0200) == 0, "chmod secret_file 0200");
    require(close(sfd) == 0, "close secret_file");

    int pfd = open(public_file, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(pfd >= 0, "create readable public_file");
    require(chmod(public_file, 0644) == 0, "chmod public_file 0644");
    require(close(pfd) == 0, "close public_file");

    require(mkdir(secret_dir, 0700) == 0, "mkdir secret_dir 0700");
    require(chmod(secret_dir, 0700) == 0, "chmod secret_dir 0700");

    pid_t pid = fork();
    require(pid >= 0, "fork child for MAY_READ permission test");
    if (pid == 0) {
        require(setgid(65534) == 0, "drop gid to 65534");
        require(setuid(65534) == 0, "drop uid to 65534");

        int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
        require(fd >= 0, "child inotify_init1");

        errno = 0;
        require(raw_inotify_add_watch(fd, secret_file, IN_MODIFY) == -1 && errno == EACCES,
                "unreadable file returns EACCES");

        errno = 0;
        require(raw_inotify_add_watch(fd, secret_dir, IN_CREATE) == -1 && errno == EACCES,
                "unreadable directory returns EACCES");

        /* IN_ONLYDIR ENOTDIR check happens in user_path_at before MAY_READ EACCES. */
        errno = 0;
        require(raw_inotify_add_watch(fd, secret_file, IN_MODIFY | IN_ONLYDIR) == -1 &&
                    errno == ENOTDIR,
                "IN_ONLYDIR on unreadable regular file returns ENOTDIR before EACCES");

        long wd_ok = raw_inotify_add_watch(fd, public_file, IN_MODIFY);
        require(wd_ok >= 0, "readable file succeeds for unprivileged process");

        require(close(fd) == 0, "child close inotify fd");
        _exit(0);
    }

    int status = 0;
    require(waitpid(pid, &status, 0) == pid, "waitpid for MAY_READ child");
    require(WIFEXITED(status) && WEXITSTATUS(status) == 0,
            "MAY_READ permission child exited cleanly");

    require(rmdir(secret_dir) == 0, "rmdir secret_dir");
    require(unlink(secret_file) == 0, "unlink secret_file");
    require(unlink(public_file) == 0, "unlink public_file");
    require(rmdir(perm_dir) == 0, "rmdir perm_dir");
}

static void test_hardlink_inode_identity(const char *dir)
{
    char hl_dir[256];
    char link_a[272];
    char link_b[272];
    snprintf(hl_dir, sizeof(hl_dir), "%s/hardlink", dir);
    snprintf(link_a, sizeof(link_a), "%s/hardlink/a.txt", dir);
    snprintf(link_b, sizeof(link_b), "%s/hardlink/b.txt", dir);

    require(mkdir(hl_dir, 0755) == 0, "mkdir hardlink dir");
    int create_fd = open(link_a, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(create_fd >= 0, "create hardlink source file");
    require(close(create_fd) == 0, "close hardlink source file");
    require(link(link_a, link_b) == 0, "create hardlink alias");

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd >= 0, "inotify_init1 for hardlink test");

    long wd_a = raw_inotify_add_watch(fd, link_a, IN_MODIFY);
    require(wd_a >= 0, "watch first hardlink path");

    /* Hardlink alias refers to the same inode: IN_MASK_CREATE must fail with EEXIST. */
    errno = 0;
    require(raw_inotify_add_watch(fd, link_b, IN_CLOSE_WRITE | IN_MASK_CREATE) == -1 &&
                errno == EEXIST,
            "IN_MASK_CREATE via hardlink alias returns EEXIST");

    /* IN_MASK_ADD via hardlink alias updates the existing watch descriptor. */
    long wd_added = raw_inotify_add_watch(fd, link_b, IN_CLOSE_WRITE | IN_MASK_ADD);
    require(wd_added == wd_a, "IN_MASK_ADD via hardlink alias returns same wd");

    int b_fd = open(link_b, O_WRONLY | O_CLOEXEC);
    require(b_fd >= 0, "open hardlink alias for write");
    require(write(b_fd, "alias", 5) == 5, "write via hardlink alias");
    require(close(b_fd) == 0, "close hardlink alias");

    alignas(struct inotify_event) char buf[512];
    int saw_modify = 0;
    int saw_close_write = 0;
    for (;;) {
        errno = 0;
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n == -1 && errno == EAGAIN) {
            break;
        }
        require(n >= (ssize_t)sizeof(struct inotify_event), "read hardlink alias events");
        ssize_t off = 0;
        while (off < n) {
            struct inotify_event *ev = (struct inotify_event *)(buf + off);
            require(ev->wd == (int)wd_a, "hardlink alias event uses original wd");
            require(ev->len == 0, "file watch event has no filename");
            if (ev->mask & IN_MODIFY) {
                saw_modify = 1;
            }
            if (ev->mask & IN_CLOSE_WRITE) {
                saw_close_write = 1;
            }
            off += (ssize_t)sizeof(struct inotify_event) + (ssize_t)ev->len;
        }
    }
    require(saw_modify && saw_close_write,
            "watch receives both IN_MODIFY and IN_CLOSE_WRITE via hardlink alias");

    /* Updating without IN_MASK_ADD via hardlink alias replaces the existing watch mask. */
    long wd_replaced = raw_inotify_add_watch(fd, link_b, IN_CLOSE_WRITE | IN_DELETE_SELF);
    require(wd_replaced == wd_a, "replace via hardlink alias returns same wd");

    int a_fd = open(link_a, O_WRONLY | O_CLOEXEC);
    require(a_fd >= 0, "open original hardlink after replace");
    require(write(a_fd, "replace", 7) == 7, "write original hardlink after replace");
    require(close(a_fd) == 0, "close original hardlink after replace");

    read_expected_event(fd, (int)wd_a, IN_CLOSE_WRITE, NULL,
                        "replace via hardlink alias keeps IN_CLOSE_WRITE and drops IN_MODIFY");
    errno = 0;
    require(read(fd, buf, sizeof(buf)) == -1 && errno == EAGAIN,
            "no unexpected IN_MODIFY after hardlink replace");

    int dir_fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(dir_fd >= 0, "inotify_init1 for hardlink parent dir");
    long wd_dir = raw_inotify_add_watch(dir_fd, hl_dir, IN_DELETE);
    require(wd_dir >= 0, "watch hardlink parent dir for IN_DELETE");

    /* Unlinking the original name while another hardlink remains keeps the inode watch alive. */
    require(unlink(link_a) == 0, "unlink first hardlink name");
    read_expected_event(dir_fd, (int)wd_dir, IN_DELETE, "a.txt",
                        "parent dir watch observes IN_DELETE on first hardlink unlink");
    errno = 0;
    require(read(fd, buf, sizeof(buf)) == -1 && errno == EAGAIN,
            "unlinking first hardlink emits neither IN_DELETE_SELF nor IN_IGNORED");

    b_fd = open(link_b, O_WRONLY | O_CLOEXEC);
    require(b_fd >= 0, "open remaining hardlink after unlink");
    require(write(b_fd, "alive", 5) == 5, "write remaining hardlink after unlink");
    require(close(b_fd) == 0, "close remaining hardlink after unlink");
    read_expected_event(fd, (int)wd_a, IN_CLOSE_WRITE, NULL,
                        "inode watch survives unlink while another hardlink remains");

    /* Unlinking the final hardlink removes the inode watch and emits IN_DELETE_SELF + IN_IGNORED. */
    require(unlink(link_b) == 0, "unlink final hardlink name");
    read_expected_event(dir_fd, (int)wd_dir, IN_DELETE, "b.txt",
                        "parent dir watch observes IN_DELETE on final hardlink unlink");

    int saw_delete_self = 0;
    int saw_ignored = 0;
    for (;;) {
        errno = 0;
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n == -1 && errno == EAGAIN) {
            break;
        }
        require(n >= (ssize_t)sizeof(struct inotify_event), "read final hardlink delete events");
        ssize_t off = 0;
        while (off < n) {
            struct inotify_event *ev = (struct inotify_event *)(buf + off);
            require(ev->wd == (int)wd_a, "final delete event uses original wd");
            require(ev->len == 0, "final delete event has no filename");
            if (ev->mask & IN_DELETE_SELF) {
                require(!saw_ignored, "IN_DELETE_SELF precedes IN_IGNORED");
                saw_delete_self = 1;
            } else if (ev->mask & IN_IGNORED) {
                require(saw_delete_self, "IN_IGNORED follows IN_DELETE_SELF");
                saw_ignored = 1;
            } else {
                require(0, "unexpected event mask on final hardlink unlink");
            }
            off += (ssize_t)sizeof(struct inotify_event) + (ssize_t)ev->len;
        }
    }
    require(saw_delete_self && saw_ignored,
            "final hardlink unlink emits IN_DELETE_SELF followed by IN_IGNORED");
    errno = 0;
    require(inotify_rm_watch(fd, (int)wd_a) == -1 && errno == EINVAL,
            "removed hardlink inode watch is no longer valid");

    require(close(dir_fd) == 0, "close hardlink dir inotify fd");
    require(close(fd) == 0, "close hardlink inotify fd");
    require(rmdir(hl_dir) == 0, "rmdir hardlink dir");
}

static void test_rmdir_delete_self_clears_isdir(const char *dir)
{
    char target_dir[256];
    snprintf(target_dir, sizeof(target_dir), "%s/rmdir_self", dir);

    require(mkdir(target_dir, 0755) == 0, "mkdir rmdir_self");

    int parent_fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    int self_fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(parent_fd >= 0 && self_fd >= 0, "inotify_init1 for rmdir IN_DELETE_SELF test");

    long wd_parent = raw_inotify_add_watch(parent_fd, dir, IN_DELETE);
    long wd_self = raw_inotify_add_watch(self_fd, target_dir, IN_DELETE_SELF);
    require(wd_parent >= 0 && wd_self >= 0, "add parent and self directory watches");

    require(rmdir(target_dir) == 0, "rmdir rmdir_self");

    /* Parent directory watch keeps IN_ISDIR on IN_DELETE. */
    read_expected_event(parent_fd, (int)wd_parent, IN_DELETE | IN_ISDIR, "rmdir_self",
                        "parent dir watch receives IN_DELETE | IN_ISDIR on rmdir");

    /* Self directory watch must NOT include IN_ISDIR on IN_DELETE_SELF, followed by IN_IGNORED. */
    alignas(struct inotify_event) char buf[512];
    int step = 0;
    for (;;) {
        errno = 0;
        ssize_t n = read(self_fd, buf, sizeof(buf));
        if (n == -1 && errno == EAGAIN) {
            break;
        }
        require(n >= (ssize_t)sizeof(struct inotify_event), "read rmdir self events");
        ssize_t off = 0;
        while (off < n) {
            struct inotify_event *ev = (struct inotify_event *)(buf + off);
            require(ev->wd == (int)wd_self, "rmdir self event wd matches");
            require(ev->len == 0, "rmdir self event has no filename");
            if (step == 0) {
                require((ev->mask & (IN_DELETE_SELF | IN_ISDIR)) == IN_DELETE_SELF,
                        "rmdir IN_DELETE_SELF must not include IN_ISDIR");
                require(ev->mask == IN_DELETE_SELF, "rmdir first event is exact IN_DELETE_SELF");
                step = 1;
            } else if (step == 1) {
                require(ev->mask == IN_IGNORED, "rmdir second event is IN_IGNORED");
                step = 2;
            } else {
                require(0, "unexpected extra event on rmdir self watch");
            }
            off += (ssize_t)sizeof(struct inotify_event) + (ssize_t)ev->len;
        }
    }
    require(step == 2, "rmdir self watch emitted IN_DELETE_SELF followed by IN_IGNORED");

    errno = 0;
    require(inotify_rm_watch(self_fd, (int)wd_self) == -1 && errno == EINVAL,
            "removed rmdir self watch returns EINVAL");

    require(close(parent_fd) == 0, "close rmdir parent inotify fd");
    require(close(self_fd) == 0, "close rmdir self inotify fd");
}

static void test_open_file_unlink_lifecycle(const char *dir)
{
    char lc_dir[256];
    char target[272];
    snprintf(lc_dir, sizeof(lc_dir), "%s/open_lifecycle", dir);
    snprintf(target, sizeof(target), "%s/open_lifecycle/open.txt", dir);

    require(mkdir(lc_dir, 0755) == 0, "mkdir open_lifecycle");
    int file_fd = open(target, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(file_fd >= 0, "open file for open-unlink lifecycle test");

    int parent_fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    int self_fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(parent_fd >= 0 && self_fd >= 0, "inotify_init1 for open-unlink lifecycle");

    long wd_parent = raw_inotify_add_watch(parent_fd, lc_dir, IN_DELETE | IN_MODIFY | IN_CLOSE_WRITE);
    long wd_self = raw_inotify_add_watch(self_fd, target, IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE_SELF);
    require(wd_parent >= 0 && wd_self >= 0, "add parent and self watches for open-unlink");

    /* Unlinking an open file emits parent IN_DELETE, but keeps the inode watch alive. */
    require(unlink(target) == 0, "unlink open file");
    read_expected_event(parent_fd, (int)wd_parent, IN_DELETE, "open.txt",
                        "parent dir receives IN_DELETE on unlink of open file");
    assert_no_events(self_fd, "unlinking open file must not emit IN_DELETE_SELF or IN_IGNORED yet");

    /* Writing through the open fd still delivers IN_MODIFY to the live inode watch. */
    require(write(file_fd, "still-open", 10) == 10, "write to unlinked open file");
    read_expected_event(self_fd, (int)wd_self, IN_MODIFY, NULL,
                        "live inode watch receives IN_MODIFY after unlink");
    read_expected_event(parent_fd, (int)wd_parent, IN_MODIFY, "open.txt",
                        "parent dir without IN_EXCL_UNLINK receives IN_MODIFY after unlink");

    /* Closing the final fd emits IN_CLOSE_WRITE, then IN_DELETE_SELF, then IN_IGNORED. */
    require(close(file_fd) == 0, "close final fd of unlinked file");
    read_expected_event(parent_fd, (int)wd_parent, IN_CLOSE_WRITE, "open.txt",
                        "parent dir receives IN_CLOSE_WRITE on final close");

    int expected_wds[3] = {(int)wd_self, (int)wd_self, (int)wd_self};
    uint32_t expected_masks[3] = {IN_CLOSE_WRITE, IN_DELETE_SELF, IN_IGNORED};
    const char *expected_names[3] = {NULL, NULL, NULL};
    read_exact_sequence(self_fd, expected_wds, expected_masks, expected_names, 3,
                        "closing final fd emits IN_CLOSE_WRITE -> IN_DELETE_SELF -> IN_IGNORED");

    errno = 0;
    require(inotify_rm_watch(self_fd, (int)wd_self) == -1 && errno == EINVAL,
            "retired open-file inode watch is removed");

    require(close(parent_fd) == 0, "close open-lifecycle parent inotify fd");
    require(close(self_fd) == 0, "close open-lifecycle self inotify fd");
    require(rmdir(lc_dir) == 0, "rmdir open_lifecycle");
}

static void test_dup_and_hardlink_open_unlink_lifecycle(const char *dir)
{
    char lc_dir[256];
    char link_a[272];
    char link_b[272];
    snprintf(lc_dir, sizeof(lc_dir), "%s/dup_hl_lifecycle", dir);
    snprintf(link_a, sizeof(link_a), "%s/dup_hl_lifecycle/a.txt", dir);
    snprintf(link_b, sizeof(link_b), "%s/dup_hl_lifecycle/b.txt", dir);

    require(mkdir(lc_dir, 0755) == 0, "mkdir dup_hl_lifecycle");
    int fd1 = open(link_a, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(fd1 >= 0, "open hardlink a.txt");
    require(link(link_a, link_b) == 0, "create hardlink b.txt");
    int fd2 = dup(fd1);
    require(fd2 >= 0, "dup open hardlink fd");

    int self_fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(self_fd >= 0, "inotify_init1 for dup+hardlink lifecycle");
    long wd_self = raw_inotify_add_watch(self_fd, link_b, IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE_SELF);
    require(wd_self >= 0, "watch inode via link_b");

    /*
     * Remove the unopened hardlink first, then unlink the opened hardlink while
     * fd1 and fd2 remain open: Linux keeps the inode watch alive until the final
     * open descriptor on the unlinked dentry closes.
     */
    require(unlink(link_b) == 0, "unlink link_b while open");
    require(unlink(link_a) == 0, "unlink link_a while open");
    assert_no_events(self_fd, "unlinking all hardlinks while fds open keeps watch alive");

    /* Closing fd1 still leaves fd2 holding the open file description. */
    require(close(fd1) == 0, "close fd1 leaving dup fd2 open");
    {
        /* Closing one of two dup fds emits IN_CLOSE_WRITE (if observed) but never IN_DELETE_SELF. */
        alignas(struct inotify_event) char drain[256];
        for (;;) {
            errno = 0;
            ssize_t n = read(self_fd, drain, sizeof(drain));
            if (n == -1 && errno == EAGAIN) {
                break;
            }
            require(n >= (ssize_t)sizeof(struct inotify_event), "drain close(fd1) events");
            ssize_t off = 0;
            while (off < n) {
                struct inotify_event *ev = (struct inotify_event *)(drain + off);
                require((ev->mask & (IN_DELETE_SELF | IN_IGNORED)) == 0,
                        "closing first dup fd must not emit IN_DELETE_SELF or IN_IGNORED");
                off += (ssize_t)sizeof(struct inotify_event) + (ssize_t)ev->len;
            }
        }
    }

    require(write(fd2, "dup", 3) == 3, "write via surviving dup fd2");
    read_expected_event(self_fd, (int)wd_self, IN_MODIFY, NULL,
                        "watch receives IN_MODIFY from surviving dup fd2");

    require(close(fd2) == 0, "close final dup fd2");
    int expected_wds[3] = {(int)wd_self, (int)wd_self, (int)wd_self};
    uint32_t expected_masks[3] = {IN_CLOSE_WRITE, IN_DELETE_SELF, IN_IGNORED};
    const char *expected_names[3] = {NULL, NULL, NULL};
    read_exact_sequence(self_fd, expected_wds, expected_masks, expected_names, 3,
                        "closing final dup fd emits IN_CLOSE_WRITE -> IN_DELETE_SELF -> IN_IGNORED");

    require(close(self_fd) == 0, "close dup+hardlink inotify fd");
    require(rmdir(lc_dir) == 0, "rmdir dup_hl_lifecycle");
}

static void test_open_dir_rmdir_lifecycle(const char *dir)
{
    char target_dir[256];
    snprintf(target_dir, sizeof(target_dir), "%s/open_rmdir", dir);

    require(mkdir(target_dir, 0755) == 0, "mkdir open_rmdir");
    int dir_fd = open(target_dir, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    require(dir_fd >= 0, "open directory fd before rmdir");

    int parent_fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    int self_fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(parent_fd >= 0 && self_fd >= 0, "inotify_init1 for open-dir rmdir");

    long wd_parent = raw_inotify_add_watch(parent_fd, dir, IN_DELETE);
    long wd_self = raw_inotify_add_watch(self_fd, target_dir, IN_DELETE_SELF);
    require(wd_parent >= 0 && wd_self >= 0, "add parent and self dir watches");

    require(rmdir(target_dir) == 0, "rmdir while directory fd is open");
    read_expected_event(parent_fd, (int)wd_parent, IN_DELETE | IN_ISDIR, "open_rmdir",
                        "parent receives IN_DELETE | IN_ISDIR on rmdir");
    assert_no_events(self_fd, "rmdir with open dir fd defers IN_DELETE_SELF until close");

    require(close(dir_fd) == 0, "close open directory fd");
    int expected_wds[2] = {(int)wd_self, (int)wd_self};
    uint32_t expected_masks[2] = {IN_DELETE_SELF, IN_IGNORED};
    const char *expected_names[2] = {NULL, NULL};
    read_exact_sequence(self_fd, expected_wds, expected_masks, expected_names, 2,
                        "closing open dir fd emits exact IN_DELETE_SELF (no IN_ISDIR) -> IN_IGNORED");

    require(close(parent_fd) == 0, "close open-dir parent inotify fd");
    require(close(self_fd) == 0, "close open-dir self inotify fd");
}

static void test_rename_write_and_name_reuse_excl_unlink(const char *dir)
{
    char rw_dir[256];
    char old_path[272];
    char new_path[272];
    char reuse_path[272];
    snprintf(rw_dir, sizeof(rw_dir), "%s/rename_reuse", dir);
    snprintf(old_path, sizeof(old_path), "%s/rename_reuse/old.txt", dir);
    snprintf(new_path, sizeof(new_path), "%s/rename_reuse/new.txt", dir);
    snprintf(reuse_path, sizeof(reuse_path), "%s/rename_reuse/reuse.txt", dir);

    require(mkdir(rw_dir, 0755) == 0, "mkdir rename_reuse");

    int fd_excl = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd_excl >= 0, "inotify_init1 for rename/reuse IN_EXCL_UNLINK");
    long wd_excl = raw_inotify_add_watch(
        fd_excl, rw_dir, IN_MODIFY | IN_CLOSE_WRITE | IN_EXCL_UNLINK);
    require(wd_excl >= 0, "watch rename_reuse with IN_EXCL_UNLINK");

    /* Renaming an open file keeps it Linked with its updated component name. */
    int moved_fd = open(old_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(moved_fd >= 0, "create old.txt");
    require(rename(old_path, new_path) == 0, "rename old.txt -> new.txt");
    require(write(moved_fd, "moved", 5) == 5, "write after rename");
    require(close(moved_fd) == 0, "close renamed file");

    int moved_wds[2] = {(int)wd_excl, (int)wd_excl};
    uint32_t moved_masks[2] = {IN_MODIFY, IN_CLOSE_WRITE};
    const char *moved_names[2] = {"new.txt", "new.txt"};
    read_exact_sequence(fd_excl, moved_wds, moved_masks, moved_names, 2,
                        "write/close after rename delivers new.txt under IN_EXCL_UNLINK");
    require(unlink(new_path) == 0, "unlink new.txt");

    /* Unlinking reuse.txt and creating a new file at reuse.txt keeps old_fd Disconnected. */
    int old_fd = open(reuse_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(old_fd >= 0, "create initial reuse.txt");
    int self_fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(self_fd >= 0, "inotify_init1 for reused name watches");
    long wd_old = raw_inotify_add_watch(self_fd, reuse_path, IN_MODIFY | IN_DELETE_SELF);
    require(wd_old >= 0, "watch initial reuse.txt inode");

    require(unlink(reuse_path) == 0, "unlink initial reuse.txt");
    int new_fd = open(reuse_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(new_fd >= 0, "create replacement reuse.txt");
    long wd_new = raw_inotify_add_watch(self_fd, reuse_path, IN_MODIFY | IN_DELETE_SELF);
    require(wd_new >= 0 && wd_new != wd_old, "replacement reuse.txt has distinct inode watch");

    /* Writing to old unlinked fd is suppressed on IN_EXCL_UNLINK parent, but hits old inode watch. */
    require(write(old_fd, "old", 3) == 3, "write to unlinked old reuse.txt fd");
    assert_no_events(fd_excl, "IN_EXCL_UNLINK still suppresses unlinked old fd after name reuse");
    read_expected_event(self_fd, (int)wd_old, IN_MODIFY, NULL,
                        "old inode watch still receives IN_MODIFY after name reuse");

    /* Writing to replacement linked fd is visible on IN_EXCL_UNLINK parent and hits new inode watch. */
    require(write(new_fd, "new", 3) == 3, "write to replacement reuse.txt fd");
    read_expected_event(fd_excl, (int)wd_excl, IN_MODIFY, "reuse.txt",
                        "IN_EXCL_UNLINK delivers IN_MODIFY for replacement linked reuse.txt");
    read_expected_event(self_fd, (int)wd_new, IN_MODIFY, NULL,
                        "new inode watch receives IN_MODIFY");

    require(close(old_fd) == 0, "close unlinked old reuse.txt fd");
    assert_no_events(fd_excl, "IN_EXCL_UNLINK suppresses IN_CLOSE_WRITE for unlinked old fd");
    int old_retire_wds[2] = {(int)wd_old, (int)wd_old};
    uint32_t old_retire_masks[2] = {IN_DELETE_SELF, IN_IGNORED};
    const char *old_retire_names[2] = {NULL, NULL};
    read_exact_sequence(self_fd, old_retire_wds, old_retire_masks, old_retire_names, 2,
                        "closing unlinked old fd retires only old inode watch");

    require(close(new_fd) == 0, "close replacement reuse.txt fd");
    read_expected_event(fd_excl, (int)wd_excl, IN_CLOSE_WRITE, "reuse.txt",
                        "closing replacement reuse.txt emits IN_CLOSE_WRITE");
    require(unlink(reuse_path) == 0, "unlink replacement reuse.txt");
    int new_retire_wds[2] = {(int)wd_new, (int)wd_new};
    read_exact_sequence(self_fd, new_retire_wds, old_retire_masks, old_retire_names, 2,
                        "unlinking closed replacement reuse.txt retires new inode watch");

    require(close(self_fd) == 0, "close reuse self inotify fd");
    require(close(fd_excl) == 0, "close reuse excl inotify fd");
    require(rmdir(rw_dir) == 0, "rmdir rename_reuse");
}

static void test_single_fd_unlink_event_order(const char *dir)
{
    char ord_dir[256];
    char target[272];
    snprintf(ord_dir, sizeof(ord_dir), "%s/order_dir", dir);
    snprintf(target, sizeof(target), "%s/order_dir/order.txt", dir);

    require(mkdir(ord_dir, 0755) == 0, "mkdir order_dir");
    int f = open(target, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(f >= 0, "create order.txt");
    require(close(f) == 0, "close order.txt before unlink");

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd >= 0, "inotify_init1 for single-fd event order");
    long wd_parent = raw_inotify_add_watch(fd, ord_dir, IN_DELETE);
    long wd_file = raw_inotify_add_watch(fd, target, IN_DELETE_SELF);
    require(wd_parent >= 0 && wd_file >= 0, "watch parent and file on same inotify fd");

    require(unlink(target) == 0, "unlink closed order.txt");

    /*
     * On Linux, d_delete_notify() releases the last dentry reference
     * (IN_DELETE_SELF -> IN_IGNORED) before fsnotify_unlink() emits IN_DELETE.
     */
    int expected_wds[3] = {(int)wd_file, (int)wd_file, (int)wd_parent};
    uint32_t expected_masks[3] = {IN_DELETE_SELF, IN_IGNORED, IN_DELETE};
    const char *expected_names[3] = {NULL, NULL, "order.txt"};
    read_exact_sequence(fd, expected_wds, expected_masks, expected_names, 3,
                        "single-fd unlink emits IN_DELETE_SELF -> IN_IGNORED -> IN_DELETE");

    require(close(fd) == 0, "close single-fd order inotify fd");
    require(rmdir(ord_dir) == 0, "rmdir order_dir");
}

static void test_read_insufficient_buffer_and_copy_fault(const char *dir)
{
    char cf_dir[256];
    char target[272];
    snprintf(cf_dir, sizeof(cf_dir), "%s/copyfault_dir", dir);
    snprintf(target, sizeof(target), "%s/copyfault_dir/copyfault.txt", dir);

    require(mkdir(cf_dir, 0755) == 0, "mkdir copyfault_dir");

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd >= 0, "inotify_init1 for read copy-fault test");
    long wd = raw_inotify_add_watch(fd, cf_dir, IN_CREATE | IN_MODIFY | IN_CLOSE_WRITE);
    require(wd >= 0, "watch copyfault_dir");

    /* Queue 3 named events (16-byte header + 16-byte aligned "copyfault.txt\0" = 32 bytes each). */
    int f = open(target, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(f >= 0, "create copyfault.txt");
    require(write(f, "x", 1) == 1, "write copyfault.txt");
    require(close(f) == 0, "close copyfault.txt");

    /* Insufficient buffer (< 32 bytes) must return EINVAL and preserve the queued event. */
    alignas(struct inotify_event) char tiny[sizeof(struct inotify_event)];
    errno = 0;
    require(read(fd, tiny, sizeof(tiny)) == -1 && errno == EINVAL,
            "insufficient buffer returns EINVAL without dropping queued event");

    /* Copy fault on the second event must return EFAULT (even after copying the first event)
     * and consume the faulted event instead of re-queuing it. */
    long page_size = sysconf(_SC_PAGESIZE);
    require(page_size >= 4096, "valid page size for copy-fault test");
    char *pages = mmap(NULL, (size_t)page_size * 2, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(pages != MAP_FAILED, "mmap two pages for inotify copy-fault test");
    require(mprotect(pages + page_size, (size_t)page_size, PROT_NONE) == 0,
            "guard second page with PROT_NONE");

    /* Place buffer 40 bytes before the guard page: 1st 32-byte event fits in page 1,
     * 2nd 32-byte event crosses into PROT_NONE page 2. */
    char *fault_buf = pages + page_size - 40;
    errno = 0;
    require(read(fd, fault_buf, 128) == -1 && errno == EFAULT,
            "copy fault on second event returns EFAULT over earlier copied bytes");

    /* Both the 1st (copied) and 2nd (faulted) events were consumed; only the 3rd remains. */
    read_expected_event(fd, (int)wd, IN_CLOSE_WRITE, "copyfault.txt",
                        "faulted event is consumed and third event remains queued");
    assert_no_events(fd, "no extra events remain after reading third event");

    require(munmap(pages, (size_t)page_size * 2) == 0, "munmap copy-fault pages");
    require(close(fd) == 0, "close copy-fault inotify fd");
    require(unlink(target) == 0, "unlink copyfault.txt");
    require(rmdir(cf_dir) == 0, "rmdir copyfault_dir");
}

static void test_retire_without_delete_self_still_emits_ignored(const char *dir)
{
    char closed_path[256];
    char open_path[256];
    snprintf(closed_path, sizeof(closed_path), "%s/modify_only_closed.txt", dir);
    snprintf(open_path, sizeof(open_path), "%s/modify_only_open.txt", dir);

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd >= 0, "inotify_init1 for IN_MODIFY-only retirement test");

    /* 1. Closed single-link file watched with IN_MODIFY only (no IN_DELETE_SELF)
     *    must still retire and deliver IN_IGNORED on unlink. */
    int cfd = open(closed_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(cfd >= 0, "create modify_only_closed.txt");
    require(close(cfd) == 0, "close modify_only_closed.txt");
    long wd_closed = raw_inotify_add_watch(fd, closed_path, IN_MODIFY);
    require(wd_closed >= 0, "watch modify_only_closed.txt with IN_MODIFY only");

    require(unlink(closed_path) == 0, "unlink modify_only_closed.txt");
    read_expected_event(fd, (int)wd_closed, IN_IGNORED, NULL,
                        "IN_MODIFY-only watch emits IN_IGNORED on final unlink");
    assert_no_events(fd, "no IN_DELETE_SELF when not subscribed");
    errno = 0;
    require(inotify_rm_watch(fd, (int)wd_closed) == -1 && errno == EINVAL,
            "retired IN_MODIFY-only wd is removed from watch table");

    /* 2. Open single-link file watched with IN_MODIFY only defers IN_IGNORED until
     *    final close and continues delivering IN_MODIFY while open. */
    int ofd = open(open_path, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC, 0644);
    require(ofd >= 0, "create modify_only_open.txt");
    long wd_open = raw_inotify_add_watch(fd, open_path, IN_MODIFY);
    require(wd_open >= 0, "watch modify_only_open.txt with IN_MODIFY only");

    require(unlink(open_path) == 0, "unlink open modify_only_open.txt");
    assert_no_events(fd, "open IN_MODIFY-only watch does not emit IN_IGNORED on unlink");
    require(write(ofd, "hi", 2) == 2, "write to unlinked open modify_only_open.txt");
    read_expected_event(fd, (int)wd_open, IN_MODIFY, NULL,
                        "unlinked open file still delivers IN_MODIFY before close");
    require(close(ofd) == 0, "close unlinked modify_only_open.txt");
    read_expected_event(fd, (int)wd_open, IN_IGNORED, NULL,
                        "final close of IN_MODIFY-only watch emits IN_IGNORED");
    assert_no_events(fd, "no extra events after IN_IGNORED on close");

    require(close(fd) == 0, "close IN_MODIFY-only retirement inotify fd");
}

static int query_fionread(int fd)
{
    int avail = -1;
    require(ioctl(fd, FIONREAD, &avail) == 0, "ioctl(FIONREAD) succeeds");
    return avail;
}

static void assert_all_zero(const char *buf, size_t len, const char *label)
{
    for (size_t i = 0; i < len; i++) {
        require(buf[i] == 0, label);
    }
}

static void test_event_record_alignment_and_short_buffer(const char *dir)
{
    char align_dir[256];
    char path_1[280];
    char path_15[280];
    char path_16[280];
    char path_prefix_a[280];
    char path_prefix_b[280];
    snprintf(align_dir, sizeof(align_dir), "%s/align_dir", dir);
    snprintf(path_1, sizeof(path_1), "%s/align_dir/a", dir);
    snprintf(path_15, sizeof(path_15), "%s/align_dir/123456789012345", dir);
    snprintf(path_16, sizeof(path_16), "%s/align_dir/1234567890123456", dir);
    snprintf(path_prefix_a, sizeof(path_prefix_a), "%s/align_dir/b", dir);
    snprintf(path_prefix_b, sizeof(path_prefix_b), "%s/align_dir/abcdefghijklmnop", dir);

    require(mkdir(align_dir, 0755) == 0, "mkdir align_dir");

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    require(fd >= 0, "inotify_init1 for record alignment and short-buffer test");
    long wd = raw_inotify_add_watch(fd, align_dir, IN_CREATE);
    require(wd >= 0, "watch align_dir for IN_CREATE only");

    /* 1. Empty queue: short 8-byte read returns EAGAIN (not EINVAL), FIONREAD is 0. */
    alignas(struct inotify_event) char buf[128];
    require(query_fionread(fd) == 0, "empty queue FIONREAD is 0");
    errno = 0;
    require(read(fd, buf, 8) == -1 && errno == EAGAIN,
            "empty nonblocking queue read(8) returns EAGAIN");

    /* 2. Single-char name "a": Linux rounds (1 + 1) up to 16 -> 32-byte record. */
    int f = open(path_1, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(f >= 0, "create single-char file a");
    require(close(f) == 0, "close single-char file a");

    require(query_fionread(fd) == 32, "single-char file a has FIONREAD == 32");
    errno = 0;
    require(read(fd, buf, 24) == -1 && errno == EINVAL,
            "read(24) on 32-byte record returns EINVAL");
    require(query_fionread(fd) == 32,
            "failed short read(24) leaves FIONREAD unchanged at 32");

    memset(buf, 0xaa, sizeof(buf));
    ssize_t n = read(fd, buf, 32);
    require(n == 32, "read(32) consumes 32-byte record for a");
    struct inotify_event *ev = (struct inotify_event *)buf;
    require(ev->wd == (int)wd, "event a wd matches");
    require(ev->mask == IN_CREATE, "event a mask is IN_CREATE");
    require(ev->len == 16, "event a len is 16");
    require(ev->name[0] == 'a', "event a first byte is 'a'");
    assert_all_zero(ev->name + 1, 15, "event a trailing name padding is all zeros");
    require(query_fionread(fd) == 0, "FIONREAD is 0 after reading event a");

    /* 3. 15-byte name: (15 + 1) == 16 -> 32-byte record. */
    f = open(path_15, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(f >= 0, "create 15-byte file");
    require(close(f) == 0, "close 15-byte file");

    require(query_fionread(fd) == 32, "15-byte name has FIONREAD == 32");
    errno = 0;
    require(read(fd, buf, 31) == -1 && errno == EINVAL,
            "read(31) on 15-byte name record returns EINVAL");
    require(query_fionread(fd) == 32, "failed read(31) leaves FIONREAD == 32");

    memset(buf, 0xaa, sizeof(buf));
    n = read(fd, buf, 32);
    require(n == 32, "read(32) consumes 15-byte name record");
    ev = (struct inotify_event *)buf;
    require(ev->wd == (int)wd && ev->mask == IN_CREATE && ev->len == 16,
            "15-byte name event header and len == 16");
    require(memcmp(ev->name, "123456789012345", 15) == 0, "15-byte name bytes match");
    require(ev->name[15] == '\0', "15-byte name has trailing NUL at index 15");
    require(query_fionread(fd) == 0, "FIONREAD is 0 after reading 15-byte name");

    /* 4. 16-byte name: (16 + 1) rounds up to 32 -> 48-byte record. */
    f = open(path_16, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(f >= 0, "create 16-byte file");
    require(close(f) == 0, "close 16-byte file");

    require(query_fionread(fd) == 48, "16-byte name has FIONREAD == 48");
    errno = 0;
    require(read(fd, buf, 32) == -1 && errno == EINVAL,
            "read(32) on 16-byte name record returns EINVAL");
    errno = 0;
    require(read(fd, buf, 47) == -1 && errno == EINVAL,
            "read(47) on 16-byte name record returns EINVAL");
    require(query_fionread(fd) == 48, "failed short reads leave FIONREAD == 48");

    memset(buf, 0xaa, sizeof(buf));
    n = read(fd, buf, 48);
    require(n == 48, "read(48) consumes 16-byte name record");
    ev = (struct inotify_event *)buf;
    require(ev->wd == (int)wd && ev->mask == IN_CREATE && ev->len == 32,
            "16-byte name event header and len == 32");
    require(memcmp(ev->name, "1234567890123456", 16) == 0, "16-byte name bytes match");
    assert_all_zero(ev->name + 16, 16, "16-byte name trailing padding is all zeros");
    require(query_fionread(fd) == 0, "FIONREAD is 0 after reading 16-byte name");

    /* 5. Prefix read when two events are queued: returns full first record only. */
    f = open(path_prefix_a, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(f >= 0, "create prefix file b");
    require(close(f) == 0, "close prefix file b");
    f = open(path_prefix_b, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0644);
    require(f >= 0, "create prefix 16-byte file");
    require(close(f) == 0, "close prefix 16-byte file");

    require(query_fionread(fd) == 80, "two queued records total FIONREAD == 80");
    memset(buf, 0xaa, sizeof(buf));
    n = read(fd, buf, 48);
    require(n == 32, "read(48) returns complete 32-byte prefix without truncating second event");
    ev = (struct inotify_event *)buf;
    require(ev->wd == (int)wd && ev->mask == IN_CREATE && ev->len == 16 &&
                ev->name[0] == 'b',
            "prefix read returns first event b");
    assert_all_zero(ev->name + 1, 15, "prefix event b trailing padding is all zeros");
    require(query_fionread(fd) == 48, "second 48-byte event remains queued after prefix read");

    memset(buf, 0xaa, sizeof(buf));
    n = read(fd, buf, 48);
    require(n == 48, "read(48) consumes remaining 48-byte event");
    ev = (struct inotify_event *)buf;
    require(ev->wd == (int)wd && ev->mask == IN_CREATE && ev->len == 32 &&
                memcmp(ev->name, "abcdefghijklmnop", 16) == 0,
            "remaining event matches 16-byte filename");
    assert_all_zero(ev->name + 16, 16, "remaining 16-byte event trailing padding is all zeros");
    require(query_fionread(fd) == 0, "FIONREAD is 0 after draining prefix pair");

    /* 6. Unnamed IN_IGNORED keeps len == 0 (16-byte record). */
    require(inotify_rm_watch(fd, (int)wd) == 0, "rm_watch emits unnamed IN_IGNORED");
    require(query_fionread(fd) == 16, "unnamed IN_IGNORED has FIONREAD == 16");
    errno = 0;
    require(read(fd, buf, 15) == -1 && errno == EINVAL,
            "read(15) on unnamed IN_IGNORED returns EINVAL");
    require(query_fionread(fd) == 16, "failed read(15) leaves IN_IGNORED FIONREAD == 16");

    memset(buf, 0xaa, sizeof(buf));
    n = read(fd, buf, 16);
    require(n == 16, "read(16) consumes unnamed IN_IGNORED");
    ev = (struct inotify_event *)buf;
    require(ev->wd == (int)wd && ev->mask == IN_IGNORED && ev->len == 0,
            "unnamed IN_IGNORED has len == 0");
    require(query_fionread(fd) == 0, "FIONREAD is 0 after reading IN_IGNORED");
    errno = 0;
    require(read(fd, buf, 8) == -1 && errno == EAGAIN,
            "read(8) returns EAGAIN again once queue is empty");

    require(close(fd) == 0, "close alignment test inotify fd");
    require(unlink(path_1) == 0, "unlink a");
    require(unlink(path_15) == 0, "unlink 15-byte file");
    require(unlink(path_16) == 0, "unlink 16-byte file");
    require(unlink(path_prefix_a) == 0, "unlink b");
    require(unlink(path_prefix_b) == 0, "unlink prefix 16-byte file");
    require(rmdir(align_dir) == 0, "rmdir align_dir");
}

int main(void)
{
    const char *dir = "/tmp/starry_bugfix_inotify_add_watch";
    rmdir(dir);
    require(mkdir(dir, 0755) == 0, "mkdir /tmp/starry_bugfix_inotify_add_watch");

    test_add_watch_flags_and_order(dir);
    test_excl_unlink(dir);
    test_may_read_permission(dir);
    test_hardlink_inode_identity(dir);
    test_rmdir_delete_self_clears_isdir(dir);
    test_open_file_unlink_lifecycle(dir);
    test_dup_and_hardlink_open_unlink_lifecycle(dir);
    test_open_dir_rmdir_lifecycle(dir);
    test_rename_write_and_name_reuse_excl_unlink(dir);
    test_single_fd_unlink_event_order(dir);
    test_read_insufficient_buffer_and_copy_fault(dir);
    test_retire_without_delete_self_still_emits_ignored(dir);
    test_event_record_alignment_and_short_buffer(dir);

    require(rmdir(dir) == 0, "rmdir /tmp/starry_bugfix_inotify_add_watch");
    printf("PASS: bugfix-inotify-add-watch\n");
    return 0;
}
