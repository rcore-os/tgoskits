#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define BUF_SIZE 65536

struct mi_entry {
    long mount_id;
    long parent_id;
    long shared_id;
    long master_id;
    char mount_point[256];
};
static int read_mountinfo(char *buf, size_t size) {
    FILE *file = fopen("/proc/self/mountinfo", "r");
    if (!file)
        return -1;
    size_t count = fread(buf, 1, size - 1, file);
    fclose(file);
    buf[count] = '\0';
    return (int)count;
}

static int find_mount_entry(const char *buf, const char *path,
                            struct mi_entry *entry) {
    char absolute[256];
    if (snprintf(absolute, sizeof(absolute), "%s/%s", getenv("STARRY_TEST_TMPDIR"), path)
        >= (int)sizeof(absolute))
        return 0;
    char *copy = strdup(buf);
    if (!copy)
        return 0;
    char *save = NULL;
    for (char *line = strtok_r(copy, "\n", &save); line;
         line = strtok_r(NULL, "\n", &save)) {
        char root[256];
        char options[256];
        int major;
        int minor;
        if (sscanf(line, "%ld %ld %d:%d %255s %255s %255s",
                   &entry->mount_id, &entry->parent_id, &major, &minor, root,
                   entry->mount_point, options) == 7 &&
            strcmp(entry->mount_point, absolute) == 0) {
            entry->shared_id = 0;
            entry->master_id = 0;
            char *separator = strstr(line, " - ");
            if (separator) {
                *separator = '\0';
                char *field_save = NULL;
                for (char *field = strtok_r(line, " ", &field_save); field;
                     field = strtok_r(NULL, " ", &field_save)) {
                    if (strncmp(field, "shared:", 7) == 0)
                        sscanf(field, "shared:%ld", &entry->shared_id);
                    else if (strncmp(field, "master:", 7) == 0)
                        sscanf(field, "master:%ld", &entry->master_id);
                }
            }
            free(copy);
            return 1;
        }
    }
    free(copy);
    return 0;
}

static int make_dir(const char *path) {
    if (mkdir(path, 0755) == 0)
        return 0;
    fprintf(stderr, "FAIL: mkdir %s: %s\n", path, strerror(errno));
    return 1;
}

static int write_text(const char *path, const char *text) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0)
        return 1;
    size_t size = strlen(text);
    int result = write(fd, text, size) != (ssize_t)size;
    if (close(fd) < 0)
        result = 1;
    return result;
}

static int map_namespace_ids(uid_t uid, gid_t gid) {
    char map[64];
    if (write_text("/proc/self/setgroups", "deny\n"))
        return 1;
    snprintf(map, sizeof(map), "0 %lu 1\n", (unsigned long)uid);
    if (write_text("/proc/self/uid_map", map))
        return 1;
    snprintf(map, sizeof(map), "0 %lu 1\n", (unsigned long)gid);
    return write_text("/proc/self/gid_map", map);
}

static int exchange_token(int fd, char token, int sending) {
    char received;
    if (sending)
        return write(fd, &token, 1) != 1;
    return read(fd, &received, 1) != 1 || received != token;
}

static int expect_marker(const char *path, int present) {
    char bytes[8];
    int fd = open(path, O_RDONLY);
    if (!present) {
        if (fd >= 0)
            close(fd);
        return fd >= 0 || errno != ENOENT;
    }
    if (fd < 0)
        return 1;
    int result = read(fd, bytes, sizeof(bytes)) != 6 ||
                 memcmp(bytes, "marker", 6) != 0;
    close(fd);
    return result;
}

static int namespace_propagation_child(int events, int commands, long master,
                                       uid_t uid, gid_t gid) {
    const char *stage = "unshare inherited shared tree";
    if (syscall(SYS_unshare, CLONE_NEWUSER | CLONE_NEWNS) < 0 ||
        map_namespace_ids(uid, gid))
        goto fail;
    char buf[BUF_SIZE];
    struct mi_entry entry;
    stage = "inherit a slave without joining the parent's peer group";
    if (read_mountinfo(buf, sizeof(buf)) < 0 ||
        !find_mount_entry(buf, "prop_owner", &entry) ||
        entry.shared_id != 0 || entry.master_id != master)
        goto fail;
    stage = "make inherited slave shared while retaining its master";
    if (syscall(SYS_mount, NULL, "prop_owner", NULL, MS_SHARED, NULL) < 0 ||
        read_mountinfo(buf, sizeof(buf)) < 0 ||
        !find_mount_entry(buf, "prop_owner", &entry) ||
        entry.shared_id == 0 || entry.master_id != master ||
        exchange_token(events, 'R', 1) || exchange_token(commands, 'U', 0))
        goto fail;
    stage = "observe parent mount after the shared-slave transition";
    if (expect_marker("prop_owner/up/marker", 1))
        goto fail;
    stage = "publish a local downstream mount";
    if (syscall(SYS_mount, "tmpfs", "prop_owner/down", "tmpfs", 0, NULL) < 0 ||
        write_text("prop_owner/down/marker", "marker") ||
        exchange_token(events, 'D', 1) || exchange_token(commands, 'P', 0))
        goto fail;
    stage = "make the inherited tree private";
    if (syscall(SYS_mount, NULL, "prop_owner", NULL, MS_PRIVATE | MS_REC, NULL) < 0 ||
        exchange_token(events, 'I', 1) || exchange_token(commands, 'L', 0))
        goto fail;
    stage = "retain old mounts but stop later upstream propagation";
    if (expect_marker("prop_owner/up/marker", 1) ||
        expect_marker("prop_owner/late/marker", 0))
        goto fail;
    return 0;
fail:
    fprintf(stderr, "FAIL: namespace propagation %s: errno=%d (%s)\n",
            stage, errno, strerror(errno));
    return 1;
}

int test_namespace_owner_propagation(void) {
    const char *root = "prop_owner";
    const char *stage = "prepare shared tree";
    int events[2] = {-1, -1}, commands[2] = {-1, -1};
    int mounted = 0, result = 1;
    pid_t child = -1;
    if (make_dir(root) || syscall(SYS_mount, "tmpfs", root, "tmpfs", 0, NULL) < 0)
        goto out;
    mounted = 1;
    if (make_dir("prop_owner/up") || make_dir("prop_owner/down") ||
        make_dir("prop_owner/late") ||
        syscall(SYS_mount, NULL, root, NULL, MS_SHARED, NULL) < 0)
        goto out;
    char buf[BUF_SIZE];
    struct mi_entry entry;
    if (read_mountinfo(buf, sizeof(buf)) < 0 ||
        !find_mount_entry(buf, root, &entry) || entry.shared_id == 0 ||
        pipe(events) < 0 || pipe(commands) < 0)
        goto out;
    uid_t uid = getuid();
    gid_t gid = getgid();
    fflush(NULL);
    child = fork();
    if (child < 0)
        goto out;
    if (child == 0) {
        close(events[0]);
        close(commands[1]);
        _exit(namespace_propagation_child(events[1], commands[0],
                                           entry.shared_id, uid, gid));
    }
    close(events[1]); events[1] = -1;
    close(commands[0]); commands[0] = -1;
    stage = "wait for the shared-slave child";
    if (exchange_token(events[0], 'R', 0))
        goto out;
    stage = "publish an upstream mount";
    if (syscall(SYS_mount, "tmpfs", "prop_owner/up", "tmpfs", 0, NULL) < 0 ||
        write_text("prop_owner/up/marker", "marker") ||
        exchange_token(commands[1], 'U', 1) || exchange_token(events[0], 'D', 0))
        goto out;
    stage = "keep a downstream mount out of its master";
    if (expect_marker("prop_owner/down/marker", 0) ||
        exchange_token(commands[1], 'P', 1) || exchange_token(events[0], 'I', 0))
        goto out;
    stage = "publish after the child became private";
    if (syscall(SYS_mount, "tmpfs", "prop_owner/late", "tmpfs", 0, NULL) < 0 ||
        write_text("prop_owner/late/marker", "marker") ||
        exchange_token(commands[1], 'L', 1))
        goto out;
    int status;
    stage = "complete the namespace observer";
    if (waitpid(child, &status, 0) != child)
        goto out;
    child = -1;
    result = !WIFEXITED(status) || WEXITSTATUS(status) != 0;
out:
    if (result)
        fprintf(stderr, "FAIL: owner propagation %s: errno=%d (%s)\n",
                stage, errno, strerror(errno));
    if (child > 0) {
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
    }
    for (int i = 0; i < 2; ++i) {
        if (events[i] >= 0) close(events[i]);
        if (commands[i] >= 0) close(commands[i]);
    }
    if (mounted && syscall(SYS_umount2, root, MNT_DETACH) < 0)
        result = 1;
    rmdir(root);
    if (!result)
        puts("PASS: namespace owner preserves one-way propagation and private detachment");
    return result;
}
