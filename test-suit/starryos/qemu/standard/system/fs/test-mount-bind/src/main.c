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

#define BUF_SIZE 65536

static int has_mount_option(const char *options, const char *expected) {
    size_t expected_len = strlen(expected);
    const char *option = options;

    while (option != NULL) {
        const char *separator = strchr(option, ',');
        size_t option_len = separator ? (size_t)(separator - option) : strlen(option);

        if (option_len == expected_len && strncmp(option, expected, expected_len) == 0) {
            return 1;
        }
        option = separator ? separator + 1 : NULL;
    }
    return 0;
}

static int check_alias_unmount_preserves_nested_mount(void) {
    const char *parent = "/bind_src/parent";
    const char *nested = "/bind_src/parent/nested";
    const char *alias = "/bind_alias";
    if (mkdir(parent, 0755) != 0 || mkdir(nested, 0755) != 0 || mkdir(alias, 0755) != 0 ||
        syscall(SYS_mount, "tmpfs", nested, "tmpfs", 0, NULL) != 0)
        return 1;
    int fd = open("/bind_src/parent/nested/marker", O_WRONLY | O_CREAT, 0600);
    if (fd < 0)
        return 1;
    int ok = write(fd, "mounted", 7) == 7;
    close(fd);
    struct stat before, after;
    if (!ok || stat(nested, &before) != 0 ||
        syscall(SYS_mount, "/bind_src", alias, NULL, MS_BIND, NULL) != 0 ||
        syscall(SYS_umount2, alias, 0) != 0 || stat(nested, &after) != 0 ||
        before.st_dev != after.st_dev)
        return 1;
    char bytes[8] = {0};
    fd = open("/bind_src/parent/nested/marker", O_RDONLY);
    if (fd < 0)
        return 1;
    ok = read(fd, bytes, sizeof(bytes)) == 7 && memcmp(bytes, "mounted", 7) == 0;
    close(fd);
    unlink("/bind_src/parent/nested/marker");
    if (syscall(SYS_umount2, nested, 0) != 0)
        return 1;
    rmdir(nested); rmdir(parent); rmdir(alias);
    return ok ? 0 : 1;
}

/* Read through the real procfs boundary after changing the process root.
 * The namespace still contains the original root and /bind_src mounts. */
static int check_rooted_mounts(const char *path, int mountinfo) {
    int fd = syscall(SYS_openat, AT_FDCWD, path, O_RDONLY, 0);
    if (fd < 0) {
        perror(path);
        return 1;
    }
    char buf[BUF_SIZE];
    size_t used = 0;
    for (;;) {
        long n = syscall(SYS_read, fd, buf + used, sizeof(buf) - 1 - used);
        if (n < 0) {
            perror("read rooted mounts");
            close(fd);
            return 1;
        }
        if (n == 0) {
            break;
        }
        used += (size_t)n;
        if (used == sizeof(buf) - 1) {
            fprintf(stderr, "FAIL: rooted mount table exceeds buffer\n");
            close(fd);
            return 1;
        }
    }
    close(fd);
    buf[used] = '\0';
    int root_count = 0, proc_count = 0;
    char *save = NULL;
    for (char *line = strtok_r(buf, "\n", &save); line;
         line = strtok_r(NULL, "\n", &save)) {
        char point[4096];
        int fields = mountinfo
            ? sscanf(line, "%*s %*s %*s %*s %4095s", point)
            : sscanf(line, "%*s %4095s", point);
        if (fields != 1) {
            fprintf(stderr, "FAIL: malformed rooted mount row: %s\n", line);
            return 1;
        }
        if (strcmp(point, "/") == 0) {
            root_count++;
        } else if (strcmp(point, "/proc") == 0) {
            proc_count++;
        } else {
            fprintf(stderr, "FAIL: mount outside chroot is visible: %s\n", point);
            return 1;
        }
    }
    if (root_count != 1 || proc_count != 1) {
        fprintf(stderr, "FAIL: %s has %d root rows and %d proc rows\n",
                path, root_count, proc_count);
        return 1;
    }
    return 0;
}

static int check_chroot_mount_visibility(void) {
    if (mkdir("/bind_dst/proc", 0755) < 0 ||
        mount("/proc", "/bind_dst/proc", NULL, MS_BIND, NULL) < 0) {
        perror("prepare chroot procfs");
        return 1;
    }
    pid_t child = fork();
    if (child < 0) {
        perror("fork chroot observer");
        return 1;
    }
    if (child == 0) {
        if (syscall(SYS_chroot, "/bind_dst") < 0 || chdir("/") < 0) {
            perror("chroot bind destination");
            _exit(1);
        }
        _exit(check_rooted_mounts("/proc/self/mountinfo", 1) ||
              check_rooted_mounts("/proc/mounts", 0));
    }
    int status;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: rooted mount visibility\n");
        return 1;
    }
    if (umount("/bind_dst/proc") < 0 || rmdir("/bind_dst/proc") < 0) {
        perror("cleanup chroot procfs");
        return 1;
    }
    return 0;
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
    if (syscall(SYS_mount, NULL, "/bind_lock_source", NULL,
                MS_PRIVATE | MS_REC, NULL) < 0)
        goto fail;
    stage = "keep inherited attachment boundaries";
    errno = 0;
    if (syscall(SYS_umount2, "/bind_lock_source", MNT_DETACH) != -1 ||
        errno != EINVAL)
        goto fail;
    stage = "reject a bind that omits a locked child mount";
    if (expect_mount_error("/bind_lock_source", "/bind_lock_copy", MS_BIND, EINVAL))
        goto fail;
    stage = "bind a subdirectory without child mounts";
    if (syscall(SYS_mount, "/bind_lock_source/leaf", "/bind_lock_leaf", NULL,
                MS_BIND, NULL) < 0 ||
        syscall(SYS_mount, NULL, "/bind_lock_leaf", NULL,
                MS_REMOUNT | MS_BIND | restrictions, NULL) < 0)
        goto fail;
    stage = "preserve locked options on the independent bind root";
    const unsigned long locked[] = {MS_RDONLY, MS_NOSUID, MS_NODEV, MS_NOEXEC};
    for (size_t i = 0; i < sizeof(locked) / sizeof(locked[0]); ++i) {
        if (expect_mount_error(NULL, "/bind_lock_leaf",
                               MS_REMOUNT | MS_BIND | (restrictions & ~locked[i]), EPERM))
            goto fail;
    }
    if (expect_mount_error(NULL, "/bind_lock_leaf",
                           MS_REMOUNT | MS_BIND | (restrictions & ~MS_NOATIME) |
                           MS_STRICTATIME, EPERM))
        goto fail;
    struct statvfs options;
    unsigned long expected = ST_RDONLY | ST_NOSUID | ST_NODEV | ST_NOEXEC | ST_NOATIME;
    if (statvfs("/bind_lock_leaf", &options) < 0 ||
        (options.f_flag & expected) != expected ||
        syscall(SYS_umount2, "/bind_lock_leaf", 0) < 0)
        goto fail;
    stage = "copy and retain locked children below an unlocked bind root";
    if (syscall(SYS_mount, "/bind_lock_source", "/bind_lock_copy", NULL,
                MS_BIND | MS_REC, NULL) < 0)
        goto fail;
    errno = 0;
    if (syscall(SYS_umount2, "/bind_lock_copy/nested", MNT_DETACH) != -1 ||
        errno != EINVAL)
        goto fail;
    int old_tree = open("/bind_lock_copy", O_RDONLY | O_DIRECTORY);
    if (old_tree < 0)
        goto fail;
    stage = "detach the unlocked root while retaining its locked child overlay";
    if (syscall(SYS_umount2, "/bind_lock_copy", MNT_DETACH) < 0) {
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
    if (syscall(SYS_mount, "tmpfs", "/bind_lock_local", "tmpfs", 0, NULL) < 0 ||
        syscall(SYS_unshare, CLONE_NEWNS) < 0 ||
        syscall(SYS_mount, NULL, "/bind_lock_local", NULL,
                MS_REMOUNT | MS_BIND | MS_NOEXEC, NULL) < 0 ||
        syscall(SYS_mount, NULL, "/bind_lock_local", NULL,
                MS_REMOUNT | MS_BIND, NULL) < 0 ||
        syscall(SYS_umount2, "/bind_lock_local", 0) < 0)
        goto fail;
    return 0;
fail:
    fprintf(stderr, "FAIL: namespace bind %s: errno=%d (%s)\n", stage,
            errno, strerror(errno));
    return 1;
}

static int check_namespace_bind_lifecycle(void) {
    const char *source = "/bind_lock_source";
    const char *destinations[] = {"/bind_lock_copy", "/bind_lock_leaf", "/bind_lock_local"};
    unsigned long restrictions = MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOATIME;
    int mounted = 0, result = 1;
    const char *stage = "prepare the inherited mount tree";
    if (mkdir(source, 0755) < 0 ||
        syscall(SYS_mount, "tmpfs", source, "tmpfs", 0, NULL) < 0)
        goto out;
    mounted = 1;
    if (mkdir("/bind_lock_source/leaf", 0755) < 0 ||
        mkdir("/bind_lock_source/nested", 0755) < 0 ||
        write_payload("/bind_lock_source/nested/underlying", "underlying") ||
        syscall(SYS_mount, "tmpfs", "/bind_lock_source/nested", "tmpfs", 0, NULL) < 0 ||
        write_payload("/bind_lock_source/nested/covered", "covered") ||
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

int main(void) {
    mkdir("/bind_src", 0755);
    mkdir("/bind_dst", 0755);

    unsigned long source_flags = MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOATIME;
    if (mount("tmpfs", "/bind_src", "tmpfs", source_flags, NULL) < 0) {
        perror("mount tmpfs /bind_src");
        return 1;
    }

    /* Create a file in source */
    FILE *f = fopen("/bind_src/hello.txt", "w");
    if (!f) {
        perror("fopen /bind_src/hello.txt");
        return 1;
    }
    if (fprintf(f, "bind mount test\n") < 0) {
        perror("fprintf /bind_src/hello.txt");
        fclose(f);
        return 1;
    }
    if (fclose(f) != 0) {
        perror("fclose /bind_src/hello.txt");
        return 1;
    }

    /* Bind mount /bind_src -> /bind_dst */
    if (mount("/bind_src", "/bind_dst", NULL, MS_BIND, NULL) < 0) {
        perror("mount --bind");
        return 1;
    }

    /* Verify /bind_dst/hello.txt is accessible */
    f = fopen("/bind_dst/hello.txt", "r");
    if (!f) {
        fprintf(stderr, "FAIL: cannot read /bind_dst/hello.txt after bind mount\n");
        return 1;
    }
    char content[256];
    if (!fgets(content, sizeof(content), f)) {
        fprintf(stderr, "FAIL: cannot read content\n");
        return 1;
    }
    fclose(f);

    if (strstr(content, "bind mount test") == NULL) {
        fprintf(stderr, "FAIL: content mismatch: %s\n", content);
        return 1;
    }

    /* Verify /bind_dst appears in mountinfo */
    f = fopen("/proc/self/mountinfo", "r");
    if (!f) {
        fprintf(stderr, "FAIL: cannot open /proc/self/mountinfo\n");
        return 1;
    }

    char buf[BUF_SIZE];
    size_t n = fread(buf, 1, sizeof(buf) - 1, f);
    fclose(f);
    buf[n] = '\0';

    char *line_saveptr = NULL;
    char *line = strtok_r(buf, "\n", &line_saveptr);
    int found = 0;
    while (line != NULL) {
        char *field_saveptr = NULL;
        char *field = strtok_r(line, " ", &field_saveptr);
        const char *mount_point = NULL;
        const char *options = NULL;

        for (int field_number = 1; field != NULL && field_number <= 6; field_number++) {
            if (field_number == 5) {
                mount_point = field;
            } else if (field_number == 6) {
                options = field;
            }
            field = strtok_r(NULL, " ", &field_saveptr);
        }

        if (mount_point != NULL && options != NULL && strcmp(mount_point, "/bind_dst") == 0) {
            found = 1;
            const char *required_options[] = {"nosuid", "nodev", "noexec", "noatime"};
            for (size_t i = 0; i < sizeof(required_options) / sizeof(required_options[0]); i++) {
                if (!has_mount_option(options, required_options[i])) {
                    fprintf(stderr, "FAIL: /bind_dst options='%s' missing %s\n", options,
                            required_options[i]);
                    return 1;
                }
            }
            break;
        }
        line = strtok_r(NULL, "\n", &line_saveptr);
    }

    if (!found) {
        fprintf(stderr, "FAIL: /bind_dst not found in mountinfo\n");
        return 1;
    }

    if (check_chroot_mount_visibility() != 0) {
        return 1;
    }

    if (check_alias_unmount_preserves_nested_mount() != 0) {
        perror("FAIL: alias unmount lost nested mount");
        return 1;
    }

    if (check_namespace_bind_lifecycle() != 0)
        return 1;

    /* Cleanup */
    umount("/bind_dst");
    unlink("/bind_src/hello.txt");
    umount("/bind_src");
    rmdir("/bind_src");
    rmdir("/bind_dst");

    printf("TEST_MOUNT_BIND_PASSED\n");
    return 0;
}
