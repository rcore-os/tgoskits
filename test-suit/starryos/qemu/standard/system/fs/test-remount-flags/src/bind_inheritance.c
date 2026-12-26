#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int check_alias_unmount_preserves_nested_mount(void) {
    const char *parent = "bind_src/parent";
    const char *nested = "bind_src/parent/nested";
    const char *alias = "bind_alias";
    if (mkdir(parent, 0755) != 0 || mkdir(nested, 0755) != 0 || mkdir(alias, 0755) != 0 ||
        syscall(SYS_mount, "tmpfs", nested, "tmpfs", 0, NULL) != 0)
        return 1;
    int fd = open("bind_src/parent/nested/marker", O_WRONLY | O_CREAT, 0600);
    if (fd < 0)
        return 1;
    int ok = write(fd, "mounted", 7) == 7;
    close(fd);
    struct stat before, after;
    if (!ok || stat(nested, &before) != 0 ||
        syscall(SYS_mount, "bind_src", alias, NULL, MS_BIND, NULL) != 0 ||
        syscall(SYS_umount2, alias, 0) != 0 || stat(nested, &after) != 0 ||
        before.st_dev != after.st_dev)
        return 1;
    char bytes[8] = {0};
    fd = open("bind_src/parent/nested/marker", O_RDONLY);
    if (fd < 0)
        return 1;
    ok = read(fd, bytes, sizeof(bytes)) == 7 && memcmp(bytes, "mounted", 7) == 0;
    close(fd);
    unlink("bind_src/parent/nested/marker");
    if (syscall(SYS_umount2, nested, 0) != 0)
        return 1;
    rmdir(nested); rmdir(parent); rmdir(alias);
    return ok ? 0 : 1;
}

static int write_payload(const char *path, const char *contents) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0)
        return 1;
    size_t size = strlen(contents);
    int failed = write(fd, contents, size) != (ssize_t)size;
    if (close(fd) < 0)
        failed = 1;
    return failed;
}

static int map_bind_namespace_ids(uid_t uid, gid_t gid) {
    char map[64];
    if (write_payload("/proc/self/setgroups", "deny\n"))
        return 1;
    snprintf(map, sizeof(map), "0 %lu 1\n", (unsigned long)uid);
    if (write_payload("/proc/self/uid_map", map))
        return 1;
    snprintf(map, sizeof(map), "0 %lu 1\n", (unsigned long)gid);
    return write_payload("/proc/self/gid_map", map);
}

static int expect_mount_error(const char *source, const char *target,
                               unsigned long flags, int expected) {
    errno = 0;
    if (syscall(SYS_mount, source, target, NULL, flags, NULL) != -1 ||
        errno != expected) {
        fprintf(stderr, "FAIL: mount %s flags=%#lx errno=%d, expected %d\n",
                target, flags, errno, expected);
        return 1;
    }
    return 0;
}

static int namespace_bind_child(uid_t uid, gid_t gid, unsigned long restrictions) {
    const char *stage = "copy the inherited tree";
    if (syscall(SYS_unshare, CLONE_NEWUSER | CLONE_NEWNS) < 0 ||
        map_bind_namespace_ids(uid, gid))
        goto fail;
    stage = "make inherited mounts private without changing their locks";
    if (syscall(SYS_mount, NULL, "bind_lock_source", NULL,
                MS_PRIVATE | MS_REC, NULL) < 0)
        goto fail;
    stage = "keep inherited attachment boundaries";
    errno = 0;
    if (syscall(SYS_umount2, "bind_lock_source", MNT_DETACH) != -1 ||
        errno != EINVAL)
        goto fail;
    stage = "reject a bind that omits a locked child mount";
    if (expect_mount_error("bind_lock_source", "bind_lock_copy", MS_BIND, EINVAL))
        goto fail;
    stage = "bind a subdirectory without child mounts";
    if (syscall(SYS_mount, "bind_lock_source/leaf", "bind_lock_leaf", NULL,
                MS_BIND, NULL) < 0 ||
        syscall(SYS_mount, NULL, "bind_lock_leaf", NULL,
                MS_REMOUNT | MS_BIND | restrictions, NULL) < 0)
        goto fail;
    stage = "preserve locked options on the independent bind root";
    const unsigned long locked[] = {MS_RDONLY, MS_NOSUID, MS_NODEV, MS_NOEXEC};
    for (size_t i = 0; i < sizeof(locked) / sizeof(locked[0]); ++i) {
        if (expect_mount_error(NULL, "bind_lock_leaf",
                               MS_REMOUNT | MS_BIND | (restrictions & ~locked[i]), EPERM))
            goto fail;
    }
    if (expect_mount_error(NULL, "bind_lock_leaf",
                           MS_REMOUNT | MS_BIND | (restrictions & ~MS_NOATIME) |
                           MS_STRICTATIME, EPERM))
        goto fail;
    struct statvfs options;
    unsigned long expected = ST_RDONLY | ST_NOSUID | ST_NODEV | ST_NOEXEC | ST_NOATIME;
    if (statvfs("bind_lock_leaf", &options) < 0 ||
        (options.f_flag & expected) != expected ||
        syscall(SYS_umount2, "bind_lock_leaf", 0) < 0)
        goto fail;
    stage = "copy and retain locked children below an unlocked bind root";
    if (syscall(SYS_mount, "bind_lock_source", "bind_lock_copy", NULL,
                MS_BIND | MS_REC, NULL) < 0)
        goto fail;
    errno = 0;
    if (syscall(SYS_umount2, "bind_lock_copy/nested", MNT_DETACH) != -1 ||
        errno != EINVAL)
        goto fail;
    int old_tree = open("bind_lock_copy", O_RDONLY | O_DIRECTORY);
    if (old_tree < 0)
        goto fail;
    stage = "detach the unlocked root while retaining its locked child overlay";
    if (syscall(SYS_umount2, "bind_lock_copy", MNT_DETACH) < 0) {
        close(old_tree);
        goto fail;
    }
    int marker = openat(old_tree, "nested/covered", O_RDONLY);
    char bytes[8] = {0};
    int retained = marker >= 0 && read(marker, bytes, sizeof(bytes)) == 7 &&
                   memcmp(bytes, "covered", 7) == 0;
    if (marker >= 0) close(marker);
    errno = 0;
    marker = openat(old_tree, "nested/underlying", O_RDONLY);
    int hidden = marker == -1 && errno == ENOENT;
    if (marker >= 0) close(marker);
    close(old_tree);
    if (!retained || !hidden)
        goto fail;
    stage = "preserve local ownership across a second namespace clone";
    if (syscall(SYS_mount, "tmpfs", "bind_lock_local", "tmpfs", 0, NULL) < 0 ||
        syscall(SYS_unshare, CLONE_NEWNS) < 0 ||
        syscall(SYS_mount, NULL, "bind_lock_local", NULL,
                MS_REMOUNT | MS_BIND | MS_NOEXEC, NULL) < 0 ||
        syscall(SYS_mount, NULL, "bind_lock_local", NULL,
                MS_REMOUNT | MS_BIND, NULL) < 0 ||
        syscall(SYS_umount2, "bind_lock_local", 0) < 0)
        goto fail;
    return 0;
fail:
    fprintf(stderr, "FAIL: namespace bind %s: errno=%d (%s)\n", stage,
            errno, strerror(errno));
    return 1;
}

static int check_namespace_bind_lifecycle(void) {
    const char *source = "bind_lock_source";
    const char *destinations[] = {"bind_lock_copy", "bind_lock_leaf", "bind_lock_local"};
    unsigned long restrictions = MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOATIME;
    int mounted = 0, result = 1;
    const char *stage = "prepare the inherited mount tree";
    if (mkdir(source, 0755) < 0 ||
        syscall(SYS_mount, "tmpfs", source, "tmpfs", 0, NULL) < 0)
        goto out;
    mounted = 1;
    if (mkdir("bind_lock_source/leaf", 0755) < 0 ||
        mkdir("bind_lock_source/nested", 0755) < 0 ||
        write_payload("bind_lock_source/nested/underlying", "underlying") ||
        syscall(SYS_mount, "tmpfs", "bind_lock_source/nested", "tmpfs", 0, NULL) < 0 ||
        write_payload("bind_lock_source/nested/covered", "covered") ||
        syscall(SYS_mount, NULL, source, NULL, MS_REMOUNT | MS_BIND | restrictions, NULL) < 0)
        goto out;
    for (size_t i = 0; i < sizeof(destinations) / sizeof(destinations[0]); ++i) {
        if (mkdir(destinations[i], 0755) < 0)
            goto out;
    }
    uid_t uid = getuid();
    gid_t gid = getgid();
    fflush(NULL);
    pid_t child = fork();
    if (child < 0)
        goto out;
    if (child == 0)
        _exit(namespace_bind_child(uid, gid, restrictions));
    int status;
    stage = "complete the namespace bind lifecycle";
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0)
        goto out;
    struct statvfs parent_options;
    unsigned long expected = ST_RDONLY | ST_NOSUID | ST_NODEV | ST_NOEXEC | ST_NOATIME;
    stage = "leave the parent's mount restrictions unchanged";
    if (statvfs(source, &parent_options) < 0 ||
        (parent_options.f_flag & expected) != expected)
        goto out;
    result = 0;
out:
    if (result)
        fprintf(stderr, "FAIL: bind lifecycle %s: errno=%d (%s)\n", stage,
                errno, strerror(errno));
    if (mounted && syscall(SYS_umount2, source, MNT_DETACH) < 0)
        result = 1;
    rmdir(source);
    for (size_t i = 0; i < sizeof(destinations) / sizeof(destinations[0]); ++i)
        rmdir(destinations[i]);
    if (!result)
        puts("PASS: inherited bind locks preserve options and detached overlays");
    return result;
}


int test_bind_inheritance(void)
{
    if (mkdir("bind_src", 0755) != 0)
        return 1;
    if (mount("tmpfs", "bind_src", "tmpfs", 0, NULL) != 0) {
        rmdir("bind_src");
        return 1;
    }
    int failed = check_alias_unmount_preserves_nested_mount();
    if (umount2("bind_src", MNT_DETACH) != 0 || rmdir("bind_src") != 0)
        failed = 1;
    return failed || check_namespace_bind_lifecycle();
}
