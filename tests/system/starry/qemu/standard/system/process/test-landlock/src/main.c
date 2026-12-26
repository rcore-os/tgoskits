#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_landlock_create_ruleset
#define SYS_landlock_create_ruleset 444
#define SYS_landlock_add_rule 445
#define SYS_landlock_restrict_self 446
#endif

#ifndef LINUX_CAPABILITY_VERSION_3
#define LINUX_CAPABILITY_VERSION_3 0x20080522u
#endif
#ifndef CAP_SYS_ADMIN
#define CAP_SYS_ADMIN 21
#endif
#ifndef MS_NOUSER
#define MS_NOUSER (1U << 31)
#endif

struct cap_header {
    uint32_t version;
    int pid;
};

struct cap_data {
    uint32_t effective;
    uint32_t permitted;
    uint32_t inheritable;
};

#define EXECUTE (1ULL << 0)
#define WRITE_FILE (1ULL << 1)
#define READ_FILE (1ULL << 2)
#define READ_DIR (1ULL << 3)
#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "landlock:%d: %s failed (errno=%d)\n", __LINE__, #expr, errno); \
    exit(1); } } while (0)
#define ERROR(expr, code) CHECK((expr) == -1 && errno == (code))

struct path_rule {
    uint64_t allowed;
    int32_t parent;
} __attribute__((packed));

static int open_file(const char *name, int flags)
{
    return syscall(SYS_openat, AT_FDCWD, name, flags, 0600);
}

static void wait_success(pid_t pid)
{
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void check_exec(const char *self)
{
    pid_t pid = fork();
    CHECK(pid >= 0);
    if (!pid) {
        uint64_t rights = WRITE_FILE;
        int fd = syscall(SYS_landlock_create_ruleset, &rights, sizeof(rights), 0);
        CHECK(fd >= 0 && syscall(SYS_landlock_restrict_self, fd, 0) == 0);
        char *const args[] = {(char *)self, "after-exec", NULL};
        syscall(SYS_execve, self, args, environ);
        CHECK(0);
    }
    wait_success(pid);
}

static void check_exec_allowed(const char *self)
{
    for (int mode = 0; mode < 3; ++mode) {
        pid_t pid = fork();
        CHECK(pid >= 0);
        if (!pid) {
            uint64_t rights = EXECUTE | READ_FILE;
            int rules = syscall(SYS_landlock_create_ruleset, &rights, sizeof(rights), 0);
            CHECK(rules >= 0);
            struct path_rule rule = {EXECUTE | READ_FILE, open_file(self, O_PATH)};
            CHECK(rule.parent >= 0);
            CHECK(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0) == 0);
            if (mode != 2) {
                rule.parent = open_file("/lib", O_PATH);
                CHECK(rule.parent >= 0);
                CHECK(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0) == 0);
            }
            CHECK(syscall(SYS_landlock_restrict_self, rules, 0) == 0);
            char *const args[] = {(char *)self,
                mode == 2 ? "unexpected-execution" : "execute-allowed", NULL};
            if (mode == 2) {
                ERROR(syscall(SYS_execve, self, args, environ), EACCES);
                puts("Landlock unauthorized ELF interpreter denied");
                _exit(0);
            }
            if (mode == 1)
                syscall(SYS_execveat, AT_FDCWD, self, args, environ, 0);
            else
                syscall(SYS_execve, self, args, environ);
            CHECK(0);
        }
        wait_success(pid);
    }
}

static void check_mount_changes(int rules)
{
    CHECK(mkdir("mount-source", 0700) == 0);
    CHECK(syscall(SYS_mount, "tmpfs", "mount-source", "tmpfs", 0, "") == 0);
    CHECK(mkdir("mount-source/old-root", 0700) == 0);
    int marker = open_file("mount-source/marker", O_CREAT | O_RDWR);
    CHECK(marker >= 0 && write(marker, "m", 1) == 1 && close(marker) == 0);
    int detached = syscall(SYS_open_tree, AT_FDCWD, "mount-source", 1);
    CHECK(detached >= 0);
    pid_t pid = fork();
    CHECK(pid >= 0);
    if (!pid) {
        CHECK(syscall(SYS_landlock_restrict_self, rules, 0) == 0);
        errno = 0;
        long bind_result = syscall(SYS_mount, "mount-source", "mount-point", NULL, MS_BIND, NULL);
        int bind_errno = errno;
        if (bind_result != -1 || bind_errno != EPERM) {
            fprintf(stderr, "Landlock bind mount returned %ld errno=%d, expected -1/%d\n",
                    bind_result, bind_errno, EPERM);
            _exit(1);
        }
        ERROR(open_file("mount-point/marker", O_RDONLY), ENOENT);
        ERROR(syscall(SYS_mount, "tmpfs", "missing-mount-point", "tmpfs", 0, (void *)1), EFAULT);
        ERROR(syscall(SYS_mount, "tmpfs", "missing-mount-point", "tmpfs", 0, ""), ENOENT);
        ERROR(syscall(SYS_mount, "tmpfs", "mount-point", "tmpfs", (unsigned long)MS_NOUSER, ""), EINVAL);
        ERROR(syscall(SYS_mount, "tmpfs", "mount-point", "tmpfs", 0, ""), EPERM);
        ERROR(syscall(SYS_mount, "mount-source", "mount-point", NULL, MS_MOVE, NULL), EPERM);
        ERROR(syscall(SYS_mount, NULL, "mount-source", NULL, MS_REMOUNT, NULL), EPERM);
        ERROR(syscall(SYS_mount, NULL, "mount-source", NULL, MS_PRIVATE, NULL), EPERM);
        ERROR(syscall(SYS_umount2, "mount-source", MNT_DETACH), EPERM);
        ERROR(syscall(SYS_move_mount, detached, "", AT_FDCWD, "mount-point", 4), EPERM);
        ERROR(syscall(SYS_pivot_root, "mount-source", "mount-source/old-root"), EPERM);
        _exit(0);
    }
    wait_success(pid);
    marker = open_file("mount-source/marker", O_RDONLY);
    char c;
    CHECK(marker >= 0 && read(marker, &c, 1) == 1 && c == 'm' && close(marker) == 0);
    ERROR(open_file("mount-point/marker", O_RDONLY), ENOENT);
    CHECK(close(detached) == 0);
    CHECK(unlink("mount-source/marker") == 0 && rmdir("mount-source/old-root") == 0);
    CHECK(syscall(SYS_umount2, "mount-source", MNT_DETACH) == 0);
    CHECK(rmdir("mount-source") == 0);
    puts("Landlock mount changes denied without side effects");
}

static void check_userns_restrict(int rules)
{
    /* Allow DAC traversal/read from an unmapped child user namespace so EACCES
     * on "old" and success on "renamed-sub/ok" strictly prove Landlock enforcement. */
    CHECK(chmod(".", 0755) == 0);
    CHECK(chmod("renamed-sub", 0755) == 0);
    CHECK(chmod("renamed-sub/ok", 0644) == 0);
    CHECK(chmod("old", 0644) == 0);

    /* Child 1: local CAP_SYS_ADMIN in a new user namespace without no_new_privs. */
    pid_t pid = fork();
    CHECK(pid >= 0);
    if (!pid) {
        CHECK(unshare(CLONE_NEWUSER) == 0);
        CHECK(prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 0);
        struct cap_header hdr = {LINUX_CAPABILITY_VERSION_3, 0};
        struct cap_data caps[2];
        memset(caps, 0, sizeof(caps));
        CHECK(syscall(SYS_capget, &hdr, caps) == 0);
        CHECK((caps[0].effective & (1u << CAP_SYS_ADMIN)) != 0);
        CHECK(syscall(SYS_landlock_restrict_self, rules, 0) == 0);
        ERROR(open_file("old", O_RDONLY), EACCES);
        CHECK(close(open_file("renamed-sub/ok", O_RDONLY)) == 0);
        _exit(0);
    }
    wait_success(pid);

    /* Child 2: dropping effective CAP_SYS_ADMIN requires no_new_privs. */
    pid = fork();
    CHECK(pid >= 0);
    if (!pid) {
        CHECK(unshare(CLONE_NEWUSER) == 0);
        CHECK(prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 0);
        struct cap_header hdr = {LINUX_CAPABILITY_VERSION_3, 0};
        struct cap_data caps[2];
        memset(caps, 0, sizeof(caps));
        CHECK(syscall(SYS_capget, &hdr, caps) == 0);
        caps[0].effective &= ~(1u << CAP_SYS_ADMIN);
        CHECK(syscall(SYS_capset, &hdr, caps) == 0);
        ERROR(syscall(SYS_landlock_restrict_self, -1, 1), EPERM);
        ERROR(syscall(SYS_landlock_restrict_self, -1, 0), EPERM);
        ERROR(syscall(SYS_landlock_restrict_self, rules, 0), EPERM);
        CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0);
        CHECK(syscall(SYS_landlock_restrict_self, rules, 0) == 0);
        ERROR(open_file("old", O_RDONLY), EACCES);
        CHECK(close(open_file("renamed-sub/ok", O_RDONLY)) == 0);
        _exit(0);
    }
    wait_success(pid);
    puts("Landlock user-namespace capability checks passed");
}

static void check_cross_layer_isolation(int split_fd)
{
    pid_t pid = fork();
    CHECK(pid >= 0);
    if (!pid) {
        uint64_t rw = READ_FILE | WRITE_FILE;
        int layer1 = syscall(SYS_landlock_create_ruleset, &rw, sizeof(rw), 0);
        int layer2 = syscall(SYS_landlock_create_ruleset, &rw, sizeof(rw), 0);
        CHECK(layer1 >= 0 && layer2 >= 0);
        struct path_rule r1 = {READ_FILE, split_fd};
        struct path_rule r2 = {WRITE_FILE, split_fd};
        CHECK(syscall(SYS_landlock_add_rule, layer1, 1, &r1, 0) == 0);
        CHECK(syscall(SYS_landlock_add_rule, layer2, 1, &r2, 0) == 0);
        CHECK(syscall(SYS_landlock_restrict_self, layer1, 0) == 0);
        CHECK(syscall(SYS_landlock_restrict_self, layer2, 0) == 0);
        /* Rights from different layers must NOT complement each other. */
        ERROR(open_file("parts/split/target", O_RDWR), EACCES);
        ERROR(open_file("parts/split/target", O_RDONLY), EACCES);
        ERROR(open_file("parts/split/target", O_WRONLY), EACCES);
        CHECK(close(layer1) == 0 && close(layer2) == 0);
        _exit(0);
    }
    wait_success(pid);
    puts("Landlock cross-layer isolation passed");
}

struct sibling_sync {
    int ready_pipe[2];
    int go_pipe[2];
};

static void *sibling_thread_fn(void *arg)
{
    struct sibling_sync *sync = (struct sibling_sync *)arg;
    char token = 'r';
    CHECK(write(sync->ready_pipe[1], &token, 1) == 1);
    CHECK(read(sync->go_pipe[0], &token, 1) == 1);
    /* Pre-existing sibling must NOT be retroactively restricted. */
    int fd = open_file("old", O_RDONLY);
    CHECK(fd >= 0 && close(fd) == 0);
    return NULL;
}

static void *child_thread_fn(void *arg)
{
    (void)arg;
    /* Thread created by a restricted thread must inherit the domain. */
    ERROR(open_file("old", O_RDONLY), EACCES);
    int fd = open_file("renamed-sub/ok", O_RDONLY);
    CHECK(fd >= 0 && close(fd) == 0);
    return NULL;
}

static void check_thread_inheritance(int rules)
{
    pid_t pid = fork();
    CHECK(pid >= 0);
    if (!pid) {
        struct sibling_sync sync;
        CHECK(pipe(sync.ready_pipe) == 0 && pipe(sync.go_pipe) == 0);
        pthread_t sibling, descendant;
        CHECK(pthread_create(&sibling, NULL, sibling_thread_fn, &sync) == 0);
        char token = 0;
        CHECK(read(sync.ready_pipe[0], &token, 1) == 1);
        CHECK(syscall(SYS_landlock_restrict_self, rules, 0) == 0);
        ERROR(open_file("old", O_RDONLY), EACCES);
        CHECK(write(sync.go_pipe[1], "g", 1) == 1);
        CHECK(pthread_join(sibling, NULL) == 0);
        CHECK(pthread_create(&descendant, NULL, child_thread_fn, NULL) == 0);
        CHECK(pthread_join(descendant, NULL) == 0);
        CHECK(close(sync.ready_pipe[0]) == 0 && close(sync.ready_pipe[1]) == 0);
        CHECK(close(sync.go_pipe[0]) == 0 && close(sync.go_pipe[1]) == 0);
        _exit(0);
    }
    wait_success(pid);
    puts("Landlock per-thread restriction and inheritance passed");
}

int main(int argc, char **argv)
{
    if (argc == 2 && !strcmp(argv[1], "unexpected-execution"))
        return 1;
    if (argc == 2 && !strcmp(argv[1], "execute-allowed")) {
        puts("Landlock executable access allowed");
        return 0;
    }
    if (argc == 2 && !strcmp(argv[1], "after-exec")) {
        ERROR(open_file("old", O_WRONLY), EACCES);
        CHECK(close(open_file("old", O_RDONLY)) == 0);
        uint64_t rights = EXECUTE;
        int fd = syscall(SYS_landlock_create_ruleset, &rights, sizeof(rights), 0);
        CHECK(fd >= 0 && syscall(SYS_landlock_restrict_self, fd, 0) == 0);
        char *const args[] = {argv[0], "unexpected-execution", NULL};
        ERROR(syscall(SYS_execve, args[0], args, environ), EACCES);
        int executable = open_file(args[0], O_PATH);
        CHECK(executable >= 0);
        ERROR(syscall(SYS_execveat, executable, "", args, environ, AT_EMPTY_PATH), EACCES);
        CHECK(close(executable) == 0);
        puts("Landlock exec inheritance and execution denial passed");
        return 0;
    }
    char *self = realpath(argv[0], NULL);
    CHECK(self != NULL);
    errno = 0;
    long version = syscall(SYS_landlock_create_ruleset, NULL, 0, 1);
    printf("Landlock ABI query: %ld (errno=%d)\n", version, errno);
    ERROR(version, EOPNOTSUPP);
    uint64_t rights = READ_FILE | WRITE_FILE | READ_DIR;
    uint64_t empty = 0;
    uint64_t unknown = 1ULL << 63;
    uint64_t unsupported_v1 = 1ULL << 5; /* REMOVE_FILE is ABI v1 but not in this subset. */
    uint64_t extended[2] = {rights, 1};
    size_t page_size = (size_t)sysconf(_SC_PAGESIZE);
    ERROR(syscall(SYS_landlock_create_ruleset, &empty, 8, 0), ENOMSG);
    ERROR(syscall(SYS_landlock_create_ruleset, &rights, 7, 0), EINVAL);
    ERROR(syscall(SYS_landlock_create_ruleset, NULL, 7, 0), EFAULT);
    ERROR(syscall(SYS_landlock_create_ruleset, NULL, 8, 0), EFAULT);
    ERROR(syscall(SYS_landlock_create_ruleset, NULL, 0, 0), EFAULT);
    ERROR(syscall(SYS_landlock_create_ruleset, NULL, 0, 2), EINVAL);
    ERROR(syscall(SYS_landlock_create_ruleset, &unknown, 8, 0), EINVAL);
    ERROR(syscall(SYS_landlock_create_ruleset, &unsupported_v1, 8, 0), EINVAL);
    ERROR(syscall(SYS_landlock_create_ruleset, &rights, 8, 2), EINVAL);
    ERROR(syscall(SYS_landlock_create_ruleset, &rights, page_size + 1, 0), E2BIG);
    ERROR(syscall(SYS_landlock_create_ruleset, extended, sizeof(extended), 0), E2BIG);
    unsigned char *fault_attr = mmap(NULL, page_size * 2, PROT_READ | PROT_WRITE,
                                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(fault_attr != MAP_FAILED);
    memset(fault_attr + page_size, 0xa5, 8);
    CHECK(mprotect(fault_attr, page_size, PROT_NONE) == 0);
    ERROR(syscall(SYS_landlock_create_ruleset, fault_attr + page_size - 8, 16, 0), E2BIG);
    CHECK(munmap(fault_attr, page_size * 2) == 0);
    int rules = syscall(SYS_landlock_create_ruleset, &rights, 8, 0);
    CHECK(rules >= 0 && fcntl(rules, F_GETFD) == FD_CLOEXEC);
    char tmp[] = "/tmp/landlock-XXXXXX";
    CHECK(mkdtemp(tmp) && chdir(tmp) == 0);
    CHECK(mkdir("sub", 0700) == 0);
    CHECK(mkdir("parts", 0700) == 0 && mkdir("parts/split", 0700) == 0);
    CHECK(mkdir("mount-point", 0700) == 0);
    int keep = open_file("old", O_CREAT | O_RDWR);
    CHECK(keep >= 0 && write(keep, "a", 1) == 1);
    CHECK(close(open_file("sub/ok", O_CREAT | O_RDWR)) == 0);
    CHECK(close(open_file("parts/split/target", O_CREAT | O_RDWR)) == 0);
    int read_only = open_file("read-only", O_CREAT | O_RDWR);
    CHECK(read_only >= 0 && write(read_only, "b", 1) == 1 && close(read_only) == 0);
    int dir = open_file("sub", O_PATH);
    int parts = open_file("parts", O_PATH);
    int split = open_file("parts/split", O_PATH);
    CHECK(dir >= 0 && parts >= 0 && split >= 0);
    struct path_rule rule = {rights, dir};
    ERROR(syscall(SYS_landlock_add_rule, -1, 99, NULL, 0), EBADF);
    ERROR(syscall(SYS_landlock_add_rule, -1, 1, NULL, 0), EBADF);
    ERROR(syscall(SYS_landlock_add_rule, rules, 99, NULL, 0), EINVAL);
    ERROR(syscall(SYS_landlock_add_rule, rules, 1, NULL, 0), EFAULT);
    ERROR(syscall(SYS_landlock_add_rule, -1, 1, &rule, 1), EINVAL);
    ERROR(syscall(SYS_landlock_add_rule, keep, 1, &rule, 0), EBADFD);
    ERROR(syscall(SYS_landlock_add_rule, -1, 1, &rule, 0), EBADF);
    rule.allowed = 0;
    ERROR(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0), ENOMSG);
    rule.allowed = EXECUTE;
    ERROR(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0), EINVAL);
    rule.allowed = rights;
    rule.parent = -1;
    ERROR(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0), EBADF);
    rule.parent = rules;
    ERROR(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0), EBADFD);
    rule.parent = keep;
    ERROR(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0), EINVAL);
    /* Add rules in non-sorted order and merge same-inode rights across calls. */
    rule.allowed = WRITE_FILE;
    rule.parent = split;
    CHECK(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0) == 0);
    rule.allowed = READ_FILE;
    rule.parent = open_file("read-only", O_PATH);
    CHECK(rule.parent >= 0 && syscall(SYS_landlock_add_rule, rules, 1, &rule, 0) == 0);
    rule.parent = dir;
    rule.allowed = READ_FILE | READ_DIR;
    CHECK(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0) == 0);
    rule.allowed = WRITE_FILE;
    CHECK(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0) == 0);
    rule.allowed = READ_FILE;
    rule.parent = parts;
    CHECK(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0) == 0);
    CHECK(rename("sub", "renamed-sub") == 0);
    check_userns_restrict(rules);
    pid_t unprivileged = fork();
    CHECK(unprivileged >= 0);
    if (!unprivileged) {
        if (geteuid() == 0)
            CHECK(setuid(65534) == 0);
        ERROR(syscall(SYS_landlock_restrict_self, -1, 1), EPERM);
        ERROR(syscall(SYS_landlock_restrict_self, -1, 0), EPERM);
        ERROR(syscall(SYS_landlock_restrict_self, rules, 0), EPERM);
        _exit(0);
    }
    wait_success(unprivileged);
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0);
    ERROR(syscall(SYS_landlock_restrict_self, -1, 0), EBADF);
    ERROR(syscall(SYS_landlock_restrict_self, keep, 0), EBADFD);
    check_cross_layer_isolation(split);
    check_thread_inheritance(rules);
    check_mount_changes(rules);
    check_exec(self);
    check_exec_allowed(self);
    free(self);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(syscall(SYS_landlock_restrict_self, rules, 0) == 0);
#ifdef SYS_renameat
        CHECK(syscall(SYS_renameat, dir, "ok", dir, "same-parent") == 0);
#else
        CHECK(syscall(SYS_renameat2, dir, "ok", dir, "same-parent", 0) == 0);
#endif
        CHECK(syscall(SYS_renameat2, dir, "same-parent", dir, "ok", 0) == 0);
#ifdef SYS_renameat
        ERROR(syscall(SYS_renameat, dir, "ok", split, "cross-parent"), EXDEV);
#endif
        ERROR(syscall(SYS_renameat2, dir, "ok", split, "target", 2), EXDEV);
#ifdef SYS_rename
        ERROR(syscall(SYS_rename, "renamed-sub/ok", "parts/split/cross-parent"), EXDEV);
#endif
        ERROR(open_file("parts/split/cross-parent", O_RDONLY), ENOENT);
        CHECK(close(open_file("renamed-sub/ok", O_RDONLY)) == 0);
        CHECK(syscall(SYS_linkat, dir, "ok", dir, "same-link", 0) == 0);
        CHECK(unlink("renamed-sub/same-link") == 0);
        ERROR(syscall(SYS_linkat, dir, "ok", split, "cross-link", 0), EXDEV);
#ifdef SYS_link
        ERROR(syscall(SYS_link, "renamed-sub/ok", "parts/split/cross-link"), EXDEV);
#endif
        ERROR(open_file("parts/split/cross-link", O_RDONLY), ENOENT);
        int allowed = open_file("renamed-sub/ok", O_RDWR);
        CHECK(allowed >= 0 && write(allowed, "ok", 2) == 2 && lseek(allowed, 0, SEEK_SET) == 0);
        char contents[2];
        CHECK(read(allowed, contents, 2) == 2 && !memcmp(contents, "ok", 2));
        CHECK(close(allowed) == 0);
#ifdef SYS_open
        CHECK(close(syscall(SYS_open, "renamed-sub/ok", O_RDONLY, 0)) == 0);
        ERROR(syscall(SYS_open, "old", O_RDONLY, 0), EACCES);
        CHECK(close(syscall(SYS_creat, "renamed-sub/created", 0600)) == 0);
        CHECK(unlink("renamed-sub/created") == 0);
        ERROR(syscall(SYS_creat, "old", 0600), EACCES);
#endif
        CHECK(close(open_file("parts/split/target", O_RDONLY)) == 0);
        CHECK(close(open_file("parts/split/target", O_WRONLY)) == 0);
        /* Rights from ancestor rules accumulate by union within a layer. */
        CHECK(close(open_file("parts/split/target", O_RDWR)) == 0);
        CHECK(close(open_file("read-only", O_RDONLY)) == 0);
        /* ABI v1 does not mediate truncation independently of the open mode. */
        CHECK(close(open_file("read-only", O_RDONLY | O_TRUNC)) == 0);
        CHECK(close(open_file("renamed-sub", O_RDONLY | O_DIRECTORY)) == 0);
        ERROR(open_file(".", O_RDONLY | O_DIRECTORY), EACCES);
        ERROR(open_file("old", O_RDONLY), EACCES);
        ERROR(open_file("old", O_WRONLY | O_TRUNC), EACCES);
        uint64_t how[3] = {O_RDONLY, 0, 0};
        ERROR(syscall(SYS_openat2, AT_FDCWD, "old", how, sizeof(how)), EACCES);
        how[2] = 0x08 | 0x04; /* RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS */
        ERROR(syscall(SYS_openat2, AT_FDCWD, "old", how, sizeof(how)), EACCES);
        CHECK(close(syscall(SYS_openat2, dir, "ok", how, sizeof(how))) == 0);
        char c;
        CHECK(pread(keep, &c, 1, 0) == 1 && c == 'a');
        rule.parent = open_file("old", O_PATH);
        CHECK(rule.parent >= 0);
        rule.allowed = READ_FILE;
        CHECK(syscall(SYS_landlock_add_rule, rules, 1, &rule, 0) == 0);
        ERROR(open_file("old", O_RDONLY), EACCES);
        uint64_t reads = READ_FILE;
        int next = syscall(SYS_landlock_create_ruleset, &reads, 8, 0);
        CHECK(next >= 0 && syscall(SYS_landlock_restrict_self, next, 0) == 0);
        for (int layer = 2; layer < 16; ++layer)
            CHECK(syscall(SYS_landlock_restrict_self, next, 0) == 0);
        ERROR(syscall(SYS_landlock_restrict_self, next, 0), E2BIG);
        CHECK(close(next) == 0 && close(rules) == 0);
        ERROR(open_file("renamed-sub/ok", O_RDONLY), EACCES);
        CHECK(close(open_file("renamed-sub/ok", O_WRONLY)) == 0);
        pid_t grandchild = fork();
        CHECK(grandchild >= 0);
        if (!grandchild) {
            ERROR(open_file("renamed-sub/ok", O_RDONLY), EACCES);
            _exit(0);
        }
        wait_success(grandchild);
        _exit(0);
    }
    wait_success(child);
    read_only = open_file("read-only", O_RDONLY);
    char preserved;
    CHECK(read_only >= 0 && read(read_only, &preserved, 1) == 0);
    CHECK(close(read_only) == 0 && unlink("read-only") == 0);
    CHECK(close(open_file("old", O_RDONLY)) == 0);
    CHECK(unlink("old") == 0 && unlink("renamed-sub/ok") == 0 &&
          rmdir("renamed-sub") == 0);
    CHECK(unlink("parts/split/target") == 0 && rmdir("parts/split") == 0 &&
          rmdir("parts") == 0 && rmdir("mount-point") == 0);
    CHECK(chdir("/") == 0 && rmdir(tmp) == 0);
    puts("Landlock file access and domain inheritance passed");
    return 0;
}
