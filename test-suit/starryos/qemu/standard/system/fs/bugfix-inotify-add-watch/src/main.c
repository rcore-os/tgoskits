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

    require(rmdir(dir) == 0, "rmdir /tmp/starry_bugfix_inotify_add_watch");
    printf("PASS: bugfix-inotify-add-watch\n");
    return 0;
}
