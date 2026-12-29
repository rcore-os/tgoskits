#define _GNU_SOURCE

#include "starry_cgroup_fixture.h"

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <unistd.h>

#define FIXTURE_MOUNT_TEMPLATE "/tmp/starry-cgroup-fixture-XXXXXX"

static int fixture_error(const char *resource, const char *operation, int error)
{
    fprintf(stderr,
            "STARRY_SYSTEM_FIXTURE_FAILED: fixture=cgroup resource=%s operation=%s errno=%d (%s)\n",
            resource, operation, error, strerror(error));
    return -1;
}

static int finish_control_io(int fd, const char *path, const char *operation, int error)
{
    if (error != 0) {
        fixture_error(path, operation, error);
    }
    if (close(fd) != 0) {
        return fixture_error(path, "close", errno);
    }
    return error == 0 ? 0 : -1;
}

/* Do not mistake another controller name, a short read, or an I/O error for
 * an absent pids token. */
static int read_pids_token(const char *path)
{
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return fixture_error(path, "open for read", errno);
    }

    char text[256];
    size_t length = 0;
    int error = 0;
    while (length < sizeof(text)) {
        ssize_t n = read(fd, text + length, sizeof(text) - length);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            error = errno;
            break;
        }
        if (n == 0) {
            break;
        }
        length += (size_t)n;
    }
    if (length == sizeof(text)) {
        error = EOVERFLOW;
    }
    if (finish_control_io(fd, path, "read controller list", error) != 0) {
        return -1;
    }
    text[length] = '\0';
    const char *whitespace = " \t\r\n";
    char *context = NULL;
    for (char *token = strtok_r(text, whitespace, &context); token != NULL;
         token = strtok_r(NULL, whitespace, &context)) {
        if (strcmp(token, "pids") == 0) {
            return 1;
        }
    }
    return 0;
}

static int enable_root_pids(const char *path)
{
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0) {
        return fixture_error(path, "open for +pids", errno);
    }
    const char command[] = "+pids";
    ssize_t n;
    do {
        n = write(fd, command, sizeof(command) - 1);
    } while (n < 0 && errno == EINTR);
    /* A control write is one command: never retry the suffix of a short write. */
    int error = n < 0 ? errno : (size_t)n != sizeof(command) - 1 ? EIO : 0;
    return finish_control_io(fd, path, "write +pids", error);
}

static int establish_baseline(const char *mountpoint)
{
    char controllers[sizeof(FIXTURE_MOUNT_TEMPLATE "/cgroup.controllers")];
    char subtree[sizeof(FIXTURE_MOUNT_TEMPLATE "/cgroup.subtree_control")];
    snprintf(controllers, sizeof(controllers), "%s/cgroup.controllers", mountpoint);
    snprintf(subtree, sizeof(subtree), "%s/cgroup.subtree_control", mountpoint);

    int available = read_pids_token(controllers);
    if (available < 0) {
        return -1;
    }
    if (!available) {
        return fixture_error(controllers, "require pids controller", ENODEV);
    }
    int initial = read_pids_token(subtree);
    if (initial < 0) {
        return -1;
    }
    printf("STARRY_SYSTEM_FIXTURE: cgroup root_pids initial=%s target=enabled "
           "(irreversible for this boot); nsdelegate initial=unobserved "
           "target=false (suite-established baseline, not a restore)\n",
           initial ? "enabled" : "disabled");
    fflush(stdout);

    /* An empty cgroup2 remount option list clears nsdelegate from the initial
     * namespaces. cgroup-pids verifies it by probing delegated-root access. */
    if (mount(NULL, mountpoint, NULL, MS_REMOUNT, "") != 0) {
        return fixture_error(mountpoint, "remount with nsdelegate=false", errno);
    }
    if (!initial && enable_root_pids(subtree) != 0) {
        return -1;
    }
    int current = read_pids_token(subtree);
    if (current < 0) {
        return -1;
    }
    if (!current) {
        return fixture_error(subtree, "verify +pids readback", EIO);
    }
    return 0;
}

int prepare_cgroup_fixture(char *const *names, size_t count)
{
    size_t index = 0;
    while (index < count && strcmp(names[index], "cgroup-basic") != 0 &&
           strcmp(names[index], "cgroup-pids") != 0 &&
           strcmp(names[index], "test-cgroup-ns") != 0) {
        ++index;
    }
    if (index == count) {
        return 0;
    }

    char mountpoint[] = FIXTURE_MOUNT_TEMPLATE;
    if (mkdtemp(mountpoint) == NULL) {
        return fixture_error(mountpoint, "mkdtemp", errno);
    }
    printf("STARRY_SYSTEM_FIXTURE: preparing cgroup2 in runner mount namespace "
           "required_by=%s mountpoint=%s\n", names[index], mountpoint);
    fflush(stdout);

    int result;
    if (mount("none", mountpoint, "cgroup2", 0, NULL) != 0) {
        result = fixture_error(mountpoint, "mount cgroup2", errno);
    } else {
        result = establish_baseline(mountpoint);
        if (umount(mountpoint) != 0) {
            /* Preserve the still-mounted path for diagnosis. */
            return fixture_error(mountpoint, "umount cgroup2", errno);
        }
    }
    if (rmdir(mountpoint) != 0) {
        return fixture_error(mountpoint, "rmdir", errno);
    }
    if (result == 0) {
        printf("STARRY_SYSTEM_FIXTURE_READY: cgroup root_pids=enabled "
               "nsdelegate=false (suite-established) mountpoint_removed=%s\n", mountpoint);
        fflush(stdout);
    }
    return result;
}
