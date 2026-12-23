#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include "../../../../../../common/include/test_framework.h"

#include <errno.h>
#include <limits.h>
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

static char cgroup_mount[256];
static char owned_group[512];

static const char *group_path(char out[PATH_MAX], const char *base, const char *suffix)
{
    snprintf(out, PATH_MAX, "%s%s", base, suffix);
    return out;
}

#define ROOT(suffix) group_path((char[PATH_MAX]){0}, cgroup_mount, suffix)
#define GROUP(suffix) group_path((char[PATH_MAX]){0}, owned_group, suffix)
#define PRE_ENABLE(suffix) GROUP("/before-enable" suffix)
#define CHILD(suffix) GROUP("/limited" suffix)
#define CLONE_INTO(suffix) GROUP("/clone-into" suffix)
#define NESTED_PARENT(suffix) GROUP("/nested-parent" suffix)
#define NESTED_CHILD(suffix) NESTED_PARENT("/nested-child" suffix)
#define DELEGATE(suffix) GROUP("/nsdelegate" suffix)
#define DELEGATE_LEAF(suffix) DELEGATE("/leaf" suffix)
#define CLONE_STACK_SIZE (64 * 1024)
#define CLONE_INTO_CGROUP (1ULL << 33)

struct clone_args {
    unsigned long long flags;
    unsigned long long pidfd;
    unsigned long long child_tid;
    unsigned long long parent_tid;
    unsigned long long exit_signal;
    unsigned long long stack;
    unsigned long long stack_size;
    unsigned long long tls;
    unsigned long long set_tid;
    unsigned long long set_tid_size;
    unsigned long long cgroup;
};

#define FSOPEN_CLOEXEC 0x00000001
#define FSCONFIG_CMD_CREATE 6
#define FSMOUNT_CLOEXEC 0x00000001
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004

static int contains_pids(char *controllers)
{
    char *save;
    for (char *token = strtok_r(controllers, " \t\r\n", &save);
         token != NULL; token = strtok_r(NULL, " \t\r\n", &save)) {
        if (strcmp(token, "pids") == 0)
            return 1;
    }
    return 0;
}

/* fsopen captures the hierarchy root. CREATE in a temporary cgroup
 * namespace must not publish mount options to the global hierarchy. In
 * particular a legacy mount from the initial namespace would clear nsdelegate
 * and could hide a broken suite baseline. */
static int mount_cgroup_view(const char *path)
{
    int nsfd = open("/proc/self/ns/cgroup", O_RDONLY | O_CLOEXEC);
    if (nsfd < 0)
        return -1;
    int fsfd = syscall(SYS_fsopen, "cgroup2", FSOPEN_CLOEXEC);
    int mfd = -1;
    int result = -1;
    int saved_errno;
    if (fsfd < 0 || unshare(CLONE_NEWCGROUP) != 0)
        goto out;
    int configured = syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE,
                             NULL, NULL, 0);
    int configure_errno = errno;
    int restored = setns(nsfd, CLONE_NEWCGROUP);
    CHECK_CLEANUP(restored == 0, "restore cgroup namespace after preparing a cgroup2 view");
    if (restored != 0)
        goto out;
    errno = configure_errno;
    if (configured != 0)
        goto out;
    mfd = syscall(SYS_fsmount, fsfd, FSMOUNT_CLOEXEC, 0);
    if (mfd >= 0)
        result = syscall(SYS_move_mount, mfd, "", AT_FDCWD, path,
                         MOVE_MOUNT_F_EMPTY_PATH);
out:
    saved_errno = errno;
    if (mfd >= 0)
        CHECK_CLEANUP(close(mfd) == 0, "close cgroup2 mount descriptor");
    if (fsfd >= 0)
        CHECK_CLEANUP(close(fsfd) == 0, "close cgroup2 context descriptor");
    CHECK_CLEANUP(close(nsfd) == 0, "close original cgroup namespace descriptor");
    errno = saved_errno;
    return result;
}

static int clone_child(void *arg)
{
    (void)arg;
    return 0;
}

static ssize_t read_text(const char *path, char *buf, size_t capacity)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }
    errno = 0;
    ssize_t result = read(fd, buf, capacity - 1);
    int saved_errno = errno;
    if (result >= 0) {
        buf[result] = '\0';
    }
    CHECK_CLEANUP(close(fd) == 0, "close cgroup read descriptor");
    errno = saved_errno;
    return result;
}

static int write_text(const char *path, const char *value)
{
    int fd = open(path, O_WRONLY);
    if (fd < 0) {
        return -1;
    }
    ssize_t expected = (ssize_t)strlen(value);
    ssize_t result = write(fd, value, (size_t)expected);
    int saved_errno = result < 0 ? errno : result == expected ? 0 : EIO;
    CHECK_CLEANUP(close(fd) == 0, "close cgroup write descriptor");
    errno = saved_errno;
    return result == expected ? 0 : -1;
}

static long read_number(const char *path)
{
    char buf[128];
    ssize_t nread = read_text(path, buf, sizeof(buf));
    if (nread < 0) {
        return -1;
    }
    errno = 0;
    char *end = NULL;
    long value = strtol(buf, &end, 10);
    if (end == buf || errno != 0) {
        errno = EINVAL;
        return -1;
    }
    return value;
}

static void expect_text(const char *path, const char *expected, const char *msg)
{
    char buf[128];
    ssize_t nread = read_text(path, buf, sizeof(buf));
    CHECK(nread >= 0 && strcmp(buf, expected) == 0, msg);
}

static void expect_missing(const char *path, const char *msg)
{
    errno = 0;
    int result = access(path, F_OK);
    int saved_errno = errno;
    errno = saved_errno;
    CHECK(result == -1 && saved_errno == ENOENT, msg);
}

static void expect_write_permission_denied(const char *path, const char *value,
                                           const char *msg)
{
    errno = 0;
    int fd = open(path, O_WRONLY);
    int saved_errno = errno;
    ssize_t result = -1;
    if (fd >= 0) {
        errno = 0;
        result = write(fd, value, strlen(value));
        saved_errno = errno;
        close(fd);
    }
    errno = saved_errno;
    CHECK(result == -1 && (saved_errno == EPERM || saved_errno == EACCES), msg);
}

static void expect_write_errno(const char *path, const char *value,
                               int expected_errno, const char *msg)
{
    errno = 0;
    int fd = open(path, O_WRONLY);
    int saved_errno = errno;
    ssize_t result = -1;
    if (fd >= 0) {
        errno = 0;
        result = write(fd, value, strlen(value));
        saved_errno = errno;
        close(fd);
    }
    errno = saved_errno;
    CHECK(result == -1 && saved_errno == expected_errno, msg);
}

static int check_outside_migration(uid_t opener, int expected_errno)
{
    /* The parent is visible by PID but its cgroup is outside our delegation.
     * Both openers can write the leaf; only root can write the common ancestor.
     * Always issue the write as root to exercise the descriptor's credentials. */
    pid_t parent = getppid();
    char pid[32];
    snprintf(pid, sizeof(pid), "%ld", (long)parent);
    /* The runner's workspace is private to root. Resolve the leaf directory
     * before changing euid, but open cgroup.procs as the tested uid so both
     * leaf DAC and the credential captured for migration are still tested. */
    int leaf = open(DELEGATE_LEAF(""), O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (leaf < 0) {
        perror("open delegated leaf directory");
        return 1;
    }
    if (parent <= 0 || seteuid(opener) != 0) {
        perror("prepare delegated migration opener");
        close(leaf);
        return 1;
    }
    int fd = openat(leaf, "cgroup.procs", O_WRONLY | O_CLOEXEC);
    int open_errno = errno;
    int restored = seteuid(0);
    CHECK_CLEANUP(restored == 0, "restore root after opening delegated cgroup.procs");
    int closed = close(leaf);
    CHECK_CLEANUP(closed == 0, "close delegated leaf directory");
    if (fd < 0) {
        errno = open_errno;
        perror("open writable delegated cgroup.procs as the tested uid");
    }
    if (fd < 0 || restored != 0 || closed != 0) {
        if (fd >= 0)
            CHECK_CLEANUP(close(fd) == 0, "close delegated migration descriptor");
        return 1;
    }
    ssize_t result = write(fd, pid, strlen(pid));
    int saved_errno = errno;
    CHECK_CLEANUP(close(fd) == 0, "close delegated migration descriptor");
    if (result != -1 || saved_errno != expected_errno) {
        fprintf(stderr, "FAIL | outside migration expected errno=%d (result=%zd, errno=%d)\n",
                expected_errno, result, saved_errno);
        return 1;
    }
    if (read_number(PRE_ENABLE("/cgroup.procs")) != parent ||
        read_number(PRE_ENABLE("/pids.current")) != 1 ||
        read_number(DELEGATE_LEAF("/cgroup.procs")) != getpid() ||
        read_number(DELEGATE_LEAF("/pids.current")) != 1 ||
        read_number(DELEGATE_LEAF("/pids.peak")) != 1) {
        fprintf(stderr, "FAIL | denied migration changed membership or task charges\n");
        return 1;
    }
    return 0;
}

static int check_delegated_limit(void)
{
    if (write_text(DELEGATE("/cgroup.procs"), "0") != 0 ||
        unshare(CLONE_NEWCGROUP) != 0) {
        perror("enter the test cgroup namespace");
        return 1;
    }

    char value[32];
    if (read_text(DELEGATE("/pids.max"), value, sizeof(value)) < 0 ||
        strcmp(value, "64\n") != 0) {
        fprintf(stderr, "FAIL | delegated root limit must be readable as 64\n");
        return 1;
    }
    int fd = open(DELEGATE("/pids.max"), O_WRONLY | O_CLOEXEC);
    if (fd < 0) {
        perror("open delegated root pids.max");
        return 1;
    }
    errno = 0;
    ssize_t result = write(fd, "65", 2);
    int saved_errno = errno;
    close(fd);
    if (result != -1 || saved_errno != EPERM) {
        fprintf(stderr, "FAIL | delegated root write must return EPERM (result=%zd, errno=%d)\n",
                result, saved_errno);
        return 1;
    }
    if (read_text(DELEGATE("/pids.max"), value, sizeof(value)) < 0 ||
        strcmp(value, "64\n") != 0) {
        fprintf(stderr, "FAIL | rejected write changed the delegated root limit\n");
        return 1;
    }

    /* Keep the namespace root fixed but empty of direct members before +pids. */
    if (write_text(DELEGATE_LEAF("/cgroup.procs"), "0") != 0) {
        perror("move into the delegated leaf");
        return 1;
    }
    errno = 0;
    if (write_text(DELEGATE("/cgroup.subtree_control"), "+unknown") != -1 || errno != EINVAL) {
        fprintf(stderr, "FAIL | delegated root must reject an unknown controller with EINVAL\n");
        return 1;
    }
    if (access(DELEGATE_LEAF("/pids.max"), F_OK) != -1 || errno != ENOENT) {
        fprintf(stderr, "FAIL | delegated leaf exposes pids.max before +pids\n");
        return 1;
    }
    if (write_text(DELEGATE("/cgroup.subtree_control"), "+pids") != 0) {
        perror("enable pids at the delegated root");
        return 1;
    }
    if (read_text(DELEGATE("/cgroup.subtree_control"), value, sizeof(value)) < 0 ||
        strcmp(value, "pids\n") != 0) {
        fprintf(stderr, "FAIL | delegated root must report pids enabled\n");
        return 1;
    }
    if (write_text(DELEGATE_LEAF("/pids.max"), "32") != 0 ||
        read_text(DELEGATE_LEAF("/pids.max"), value, sizeof(value)) < 0 ||
        strcmp(value, "32\n") != 0) {
        fprintf(stderr, "FAIL | delegated leaf must gain a writable pids.max\n");
        return 1;
    }
    if (chmod(DELEGATE_LEAF("/cgroup.procs"), 0666) != 0) {
        perror("allow both migration openers to write the leaf");
        return 1;
    }
    return check_outside_migration(1000, EACCES) || check_outside_migration(0, ENOENT);
}

static pid_t reap(pid_t child, int *status)
{
    pid_t result;
    do {
        result = waitpid(child, status, 0);
    } while (result < 0 && errno == EINTR);
    return result;
}

static int mkdir_checked(const char *path, const char *message)
{
    int ret = mkdir(path, 0755);
    CHECK(ret == 0, message);
    return ret;
}

static void remove_owned_group(const char *path)
{
    char message[PATH_MAX + sizeof("remove owned cgroup: ")];
    snprintf(message, sizeof(message), "remove owned cgroup: %s", path);
    CHECK_CLEANUP(rmdir(path) == 0, message);
}

static int probe_nsdelegate_disabled(void)
{
    pid_t child = fork();
    if (child == 0) {
        int prior_cleanup_failure = __cleanup_failure;
        int result = write_text(DELEGATE("/cgroup.procs"), "0") != 0 ||
                     unshare(CLONE_NEWCGROUP) != 0 ||
                     write_text(DELEGATE("/pids.max"), "65") != 0;
        if (result) {
            perror("probe nsdelegate=false by writing delegated-root pids.max");
        } else {
            char value[32];
            result = read_text(DELEGATE("/pids.max"), value, sizeof(value)) < 0 ||
                     strcmp(value, "65\n") != 0;
            if (result)
                fprintf(stderr, "FAIL | cannot read back the delegated-root write with nsdelegate=false\n");
        }
        _exit(__cleanup_failure != prior_cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED
                                                         : result);
    }
    if (child < 0)
        return 0;
    int status = 0;
    pid_t waited = reap(child, &status);
    CHECK_CLEANUP(waited == child, "reap nsdelegate=false probe child");
    if (waited != child)
        return 0;
    errno = 0;
    if (WIFEXITED(status) && WEXITSTATUS(status) == STARRY_TEST_STATUS_CLEANUP_FAILED)
        CHECK_CLEANUP(0, "nsdelegate=false probe child failed to release a resource");
    return WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

static void test_nsdelegate_limit(void)
{
    int made_leaf = 0, moved_parent = 0, attempted_remount = 0;
    if (mkdir_checked(DELEGATE(""), "create isolated nsdelegate cgroup") != 0)
        return;

    int baseline = probe_nsdelegate_disabled();
    CHECK(baseline, "suite nsdelegate=false lets the namespace root write its limit");
    if (!baseline)
        goto cleanup;
    if (mkdir_checked(DELEGATE_LEAF(""), "create leaf below the delegated root") != 0)
        goto cleanup;
    made_leaf = 1;

    attempted_remount = 1;
    int result = mount(NULL, cgroup_mount, NULL, MS_REMOUNT, "nsdelegate");
    CHECK(result == 0, "enable nsdelegate for this owned scenario");
    if (result != 0)
        goto cleanup;
    result = write_text(DELEGATE("/pids.max"), "64");
    CHECK(result == 0, "initial namespace can write the test cgroup limit");
    if (result != 0)
        goto cleanup;
    expect_text(DELEGATE("/pids.max"), "64\n", "authorized limit is readable");

    moved_parent = write_text(PRE_ENABLE("/cgroup.procs"), "0") == 0;
    CHECK(moved_parent, "place the parent outside the delegated subtree");
    if (!moved_parent)
        goto cleanup;
    pid_t child = fork();
    if (child == 0) {
        int status = check_delegated_limit();
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : status);
    }
    CHECK(child > 0, "fork the nsdelegate=true probe");
    if (child > 0) {
        int status = 0;
        pid_t waited = reap(child, &status);
        CHECK_CLEANUP(waited == child, "reap nsdelegate=true probe child");
        errno = 0;
        if (waited == child && WIFEXITED(status) && WEXITSTATUS(status) == STARRY_TEST_STATUS_CLEANUP_FAILED)
            CHECK_CLEANUP(0, "nsdelegate=true probe child failed to release a resource");
        CHECK(waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "nsdelegate protects root pids.max, allows +pids and checks migration DAC before scope");
    }
    expect_text(DELEGATE("/pids.max"), "64\n", "parent reads unchanged limit");

cleanup:
    if (moved_parent) {
        CHECK_CLEANUP(write_text(GROUP("/cgroup.procs"), "0") == 0,
                      "return the parent to the owned subtree root");
        errno = 0;
        CHECK_CLEANUP(read_number(GROUP("/cgroup.procs")) == getpid(),
                      "read back parent in the owned subtree root");
    }
    if (attempted_remount) {
        /* Restore the suite baseline, not an arbitrary pre-boot option. Even
         * a failed enable attempt must pass through the rollback and probe. */
        CHECK_CLEANUP(mount(NULL, cgroup_mount, NULL, MS_REMOUNT, "") == 0,
                      "remount cgroup2 with the suite nsdelegate=false baseline");
        CHECK_CLEANUP(probe_nsdelegate_disabled(),
                      "verify restored nsdelegate=false by writing delegated-root pids.max");
    }
    if (made_leaf)
        remove_owned_group(DELEGATE_LEAF(""));
    remove_owned_group(DELEGATE(""));
}

int main(void)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    TEST_START("cgroup-pids");
    int moved = 0, before = 0, limited = 0, target = 0, nested_parent = 0, nested_child = 0;

    int resolved = test_workspace_path(cgroup_mount, sizeof(cgroup_mount), "cgroup2");
    CHECK(resolved == 0, "resolve private cgroup2 mountpoint");
    if (resolved != 0) {
        TEST_DONE();
    }
    const char *name = strrchr(getenv("STARRY_TEST_TMPDIR"), '/') + 1;
    snprintf(owned_group, sizeof(owned_group), "%s/%s", cgroup_mount, name);

    char original[PATH_MAX], original_procs[PATH_MAX + sizeof("/cgroup.procs") + sizeof(cgroup_mount)];
    ssize_t len = read_text("/proc/self/cgroup", original, sizeof(original));
    int saved = len > 4 && len < (ssize_t)sizeof(original) - 1 &&
                strncmp(original, "0::/", 4) == 0 &&
                strchr(original, '\n') == original + len - 1;
    CHECK(saved, "save original cgroup membership");
    if (!saved) {
        TEST_DONE();
    }
    snprintf(original_procs, sizeof(original_procs), "%s%.*s/cgroup.procs",
             cgroup_mount, len == 5 ? 0 : (int)len - 4, original + 3);
    if (mkdir_checked(cgroup_mount, "create cgroup2 mountpoint") != 0) {
        TEST_DONE();
    }
    int mount_result = mount_cgroup_view(cgroup_mount);
    CHECK(mount_result == 0, "mount cgroup2");
    if (mount_result != 0)
        goto remove_mountpoint;

    int result;
    char controllers[128];
    ssize_t nread = read_text(ROOT("/cgroup.controllers"),
                               controllers, sizeof(controllers));
    CHECK(nread >= 0 && contains_pids(controllers),
          "root advertises pids");
    nread = read_text(ROOT("/cgroup.subtree_control"), controllers, sizeof(controllers));
    int fixture_ready = nread >= 0 && contains_pids(controllers);
    CHECK(fixture_ready, "suite fixture enabled pids in root cgroup.subtree_control");
    if (!fixture_ready || __cleanup_failure)
        goto unmount_cgroup;
    /* A runner hard timeout cannot execute this case's cleanup. */
    if (mkdir_checked(owned_group, "create uniquely named cgroup subtree") != 0)
        goto unmount_cgroup;
    moved = write_text(GROUP("/cgroup.procs"), "0") == 0;
    CHECK(moved, "migrate into the owned cgroup subtree");
    if (!moved || mkdir_checked(PRE_ENABLE(""), "create child before enabling pids") != 0)
        goto restore_membership;
    before = 1;
    expect_missing(PRE_ENABLE("/pids.max"),
                   "pids.max is absent before parent enables pids");
    expect_missing(ROOT("/pids.max"),
                   "root does not expose pids interface files");
    expect_missing(ROOT("/pids.peak"),
                   "root does not expose pids.peak");
    int enabled = write_text(GROUP("/cgroup.subtree_control"), "+pids");
    CHECK(enabled == 0, "enable pids for child cgroups");
    if (enabled != 0)
        goto restore_membership;
    CHECK(access(PRE_ENABLE("/pids.max"), F_OK) == 0,
          "existing child gains pids.max after enable");
    CHECK(access(PRE_ENABLE("/pids.current"), F_OK) == 0,
          "existing child gains pids.current after enable");
    CHECK(access(PRE_ENABLE("/pids.peak"), F_OK) == 0,
          "existing child gains pids.peak after enable");
    CHECK(access(PRE_ENABLE("/pids.events"), F_OK) == 0,
          "existing child gains pids.events after enable");
    if (mkdir_checked(CHILD(""), "create limited child cgroup") != 0)
        goto restore_membership;
    limited = 1;
    CHECK(access(CHILD("/pids.max"), F_OK) == 0,
          "child exposes pids.max");
    CHECK(access(CHILD("/pids.current"), F_OK) == 0,
          "child exposes pids.current");
    CHECK(access(CHILD("/pids.peak"), F_OK) == 0,
          "child exposes pids.peak");
    CHECK(access(CHILD("/pids.events"), F_OK) == 0,
          "child exposes pids.events");
    expect_text(CHILD("/pids.max"), "max\n",
                "pids.max starts unlimited");
    expect_write_errno(CHILD("/pids.max"), "-1", EINVAL,
                       "pids.max rejects negative limits");
    expect_text(CHILD("/pids.max"), "max\n",
                "invalid pids.max write leaves limit unchanged");
    expect_text(CHILD("/pids.events"), "max 0\n",
                "pids.events starts at zero");
    expect_text(CHILD("/pids.peak"), "0\n",
                "pids.peak starts at zero");
    expect_write_permission_denied(CHILD("/pids.current"), "0",
                                   "pids.current is read-only");
    expect_write_permission_denied(CHILD("/pids.peak"), "0",
                                   "pids.peak is read-only");
    expect_write_permission_denied(CHILD("/pids.events"), "max 0",
                                   "pids.events is read-only");

    result = write_text(CHILD("/cgroup.procs"), "0");
    CHECK(result == 0, "migrate current process into child");
    if (result != 0)
        goto restore_membership;
    CHECK(read_number(CHILD("/pids.current")) == 1,
          "migration charges the current task");
    CHECK(read_number(CHILD("/pids.peak")) == 1,
          "migration raises pids.peak");
    result = write_text(CHILD("/pids.max"), "2");
    CHECK(result == 0, "set pids.max to two tasks");
    if (result != 0)
        goto restore_membership;
    expect_text(CHILD("/pids.max"), "2\n",
                "pids.max reads back the configured value");

    int gate[2];
    if (__fail != 0)
        goto restore_membership;
    int ignore_sigpipe = signal(SIGPIPE, SIG_IGN) != SIG_ERR;
    CHECK(ignore_sigpipe, "keep gate write failures on the parent cleanup path");
    if (!ignore_sigpipe)
        goto restore_membership;
    int gate_result = pipe(gate);
    CHECK(gate_result == 0, "create child synchronization pipe");
    if (gate_result != 0)
        goto restore_membership;

    pid_t first = fork();
    if (first == 0) {
        close(gate[1]);
        char token;
        (void)read(gate[0], &token, sizeof(token));
        close(gate[0]);
        _exit(0);
    }
    CHECK(first > 0, "first fork stays within pids.max");
    if (first < 0) {
        CHECK_CLEANUP(close(gate[1]) == 0, "close task-limit gate writer after failed fork");
        CHECK_CLEANUP(close(gate[0]) == 0, "close task-limit gate reader after failed fork");
        goto restore_membership;
    }
    CHECK_CLEANUP(close(gate[0]) == 0, "close parent copy of task-limit gate reader");

    errno = 0;
    pid_t second = fork();
    int second_errno = errno;
    if (second == 0)
        _exit(0);
    CHECK(second == -1 && second_errno == EAGAIN,
          "second fork is rejected with EAGAIN");
    if (second > 0) {
        CHECK_CLEANUP(reap(second, NULL) == second, "reap unexpected second child");
    }
    CHECK(read_number(CHILD("/pids.current")) == 2,
          "pids.current includes parent and held child");
    CHECK(read_number(CHILD("/pids.peak")) == 2,
          "held child raises pids.peak");

    void *clone_stack = malloc(CLONE_STACK_SIZE);
    CHECK(clone_stack != NULL, "allocate clone stack");
    if (clone_stack != NULL) {
        pid_t parent_tid = -1;
        errno = 0;
        int clone_result = clone(clone_child,
                                 (char *)clone_stack + CLONE_STACK_SIZE,
                                 CLONE_PARENT_SETTID | SIGCHLD, NULL,
                                 &parent_tid);
        int clone_errno = errno;
        CHECK(clone_result == -1 && clone_errno == EAGAIN,
              "clone with parent TID is rejected with EAGAIN");
        CHECK(parent_tid == -1,
              "denied clone leaves the parent TID pointer unchanged");
        if (clone_result > 0) {
            CHECK_CLEANUP(reap(clone_result, NULL) == clone_result, "reap unexpected clone child");
        }
        free(clone_stack);
    }

    char event_text[128];
    nread = read_text(CHILD("/pids.events"), event_text, sizeof(event_text));
    CHECK(nread >= 0 && strstr(event_text, "max 2") != NULL,
          "pids.events records both denied task creations");

    char release = 'x';
    CHECK_CLEANUP(write(gate[1], &release, sizeof(release)) == (ssize_t)sizeof(release),
                  "release held child via the task-limit gate");
    CHECK_CLEANUP(close(gate[1]) == 0, "close task-limit gate writer");
    CHECK_CLEANUP(reap(first, NULL) == first, "reap held task-limit child");
    if (__cleanup_failure)
        goto restore_membership;
    CHECK(read_number(CHILD("/pids.current")) == 1,
          "child exit releases one pids charge");
    CHECK(read_number(CHILD("/pids.peak")) == 2,
          "child exit does not lower pids.peak");
    result = write_text(GROUP("/cgroup.procs"), "0");
    CHECK_CLEANUP(result == 0, "echo 0 returns current process to the owned subtree root");
    if (result != 0)
        goto restore_membership;
    CHECK(read_number(CHILD("/pids.current")) == 0,
          "migration back to the subtree root releases child charge");
    CHECK(read_number(CHILD("/pids.peak")) == 2,
          "migration back does not lower pids.peak");

    if (mkdir_checked(CLONE_INTO(""), "create clone3 target cgroup") != 0)
        goto restore_membership;
    target = 1;
    result = write_text(CLONE_INTO("/pids.max"), "0");
    CHECK(result == 0, "set clone3 target pids.max to zero");
    if (result != 0)
        goto restore_membership;
    int clone_into_fd = open(CLONE_INTO(""), O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(clone_into_fd >= 0, "open clone3 target cgroup");
    if (clone_into_fd < 0)
        goto restore_membership;
    {
        pid_t clone_into_parent_tid = -1;
        struct clone_args args = {
            .flags = CLONE_INTO_CGROUP | CLONE_PARENT_SETTID,
            .parent_tid = (unsigned long long)&clone_into_parent_tid,
            .exit_signal = SIGCHLD,
            .cgroup = (unsigned long long)clone_into_fd,
        };
        errno = 0;
        pid_t clone_into = (pid_t)syscall(SYS_clone3, &args, sizeof(args));
        int clone_into_errno = errno;
        if (clone_into == 0) {
            _exit(0);
        }
        if (clone_into > 0) {
            CHECK_CLEANUP(reap(clone_into, NULL) == clone_into, "reap unexpected clone3 child");
        }
        CHECK_CLEANUP(close(clone_into_fd) == 0, "close clone3 target descriptor");
        errno = clone_into_errno;
        CHECK(clone_into == -1 && clone_into_errno == EAGAIN,
              "clone3 target pids.max rejects child with EAGAIN");
        CHECK(clone_into_parent_tid == -1,
              "denied clone3 leaves the parent TID pointer unchanged");
    }
    CHECK(read_number(CLONE_INTO("/pids.current")) == 0,
          "denied clone3 leaves target pids.current unchanged");
    CHECK(read_number(CLONE_INTO("/pids.peak")) == 0,
          "denied clone3 at the target limit leaves pids.peak unchanged");
    expect_text(CLONE_INTO("/pids.events"), "max 1\n",
                "clone3 target records its own limit failure");

    if (mkdir_checked(NESTED_PARENT(""), "create nested pids parent") != 0)
        goto restore_membership;
    nested_parent = 1;
    result = write_text(NESTED_PARENT("/cgroup.subtree_control"), "+pids");
    CHECK(result == 0, "enable pids for nested children");
    if (result != 0)
        goto restore_membership;
    if (mkdir_checked(NESTED_CHILD(""), "create nested pids child") != 0)
        goto restore_membership;
    nested_child = 1;
    CHECK(access(NESTED_CHILD("/pids.max"), F_OK) == 0,
          "nested child exposes pids interface");
    result = write_text(NESTED_PARENT("/pids.max"), "1");
    CHECK(result == 0, "set ancestor pids.max to one task");
    if (result != 0)
        goto restore_membership;
    result = write_text(NESTED_CHILD("/cgroup.procs"), "0");
    CHECK(result == 0, "migrate current process into nested child");
    if (result != 0)
        goto restore_membership;
    CHECK(read_number(NESTED_PARENT("/pids.current")) == 1,
          "ancestor pids.current includes leaf task");
    CHECK(read_number(NESTED_CHILD("/pids.current")) == 1,
          "leaf pids.current includes current task");

    errno = 0;
    pid_t nested_fork = fork();
    int nested_fork_errno = errno;
    if (nested_fork == 0)
        _exit(0);
    CHECK(nested_fork == -1 && nested_fork_errno == EAGAIN,
          "ancestor pids.max rejects a nested fork with EAGAIN");
    if (nested_fork > 0) {
        CHECK_CLEANUP(reap(nested_fork, NULL) == nested_fork, "reap unexpected nested child");
    }
    CHECK(read_number(NESTED_PARENT("/pids.current")) == 1,
          "ancestor charge remains stable after denied nested fork");
    CHECK(read_number(NESTED_CHILD("/pids.current")) == 1,
          "leaf charge rolls back after ancestor rejects fork");
    CHECK(read_number(NESTED_PARENT("/pids.peak")) == 1,
          "ancestor rejection does not raise ancestor pids.peak");
    CHECK(read_number(NESTED_CHILD("/pids.peak")) == 2,
          "leaf pids.peak retains the rolled-back hierarchical charge");
    expect_text(NESTED_PARENT("/pids.events"), "max 1\n",
                "ancestor records the denied nested fork");
    expect_text(NESTED_CHILD("/pids.events"), "max 0\n",
                "leaf does not record a limit event after rollback");
    result = write_text(NESTED_PARENT("/pids.max"), "max");
    CHECK(result == 0, "remove the ancestor pids limit");
    if (result != 0)
        goto restore_membership;
    result = write_text(NESTED_CHILD("/pids.max"), "1");
    CHECK(result == 0, "set the leaf pids limit to its current task count");
    if (result != 0)
        goto restore_membership;

    errno = 0;
    pid_t leaf_fork = fork();
    int leaf_fork_errno = errno;
    if (leaf_fork == 0)
        _exit(0);
    CHECK(leaf_fork == -1 && leaf_fork_errno == EAGAIN,
          "leaf pids.max rejects a nested fork with EAGAIN");
    if (leaf_fork > 0) {
        CHECK_CLEANUP(reap(leaf_fork, NULL) == leaf_fork, "reap unexpected leaf child");
    }
    expect_text(NESTED_PARENT("/pids.events"), "max 2\n",
                "ancestor events include a descendant limit failure");
    expect_text(NESTED_CHILD("/pids.events"), "max 1\n",
                "leaf records its own limit failure");
    result = write_text(GROUP("/cgroup.procs"), "0");
    CHECK_CLEANUP(result == 0, "echo 0 returns nested process to the owned subtree root");
    if (result != 0)
        goto restore_membership;
    CHECK(read_number(NESTED_PARENT("/pids.current")) == 0,
          "migration back clears ancestor pids charge");
    CHECK(read_number(NESTED_CHILD("/pids.current")) == 0,
          "migration back clears leaf pids charge");
    CHECK(read_number(NESTED_PARENT("/pids.peak")) == 1,
          "migration back preserves ancestor pids.peak");
    CHECK(read_number(NESTED_CHILD("/pids.peak")) == 2,
          "migration back preserves leaf pids.peak");
    if (!__cleanup_failure)
        test_nsdelegate_limit();

restore_membership:
    if (moved) {
        char restored[PATH_MAX];
        CHECK_CLEANUP(write_text(original_procs, "0") == 0, "restore original cgroup membership");
        errno = 0;
        CHECK_CLEANUP(read_text("/proc/self/cgroup", restored, sizeof(restored)) == len &&
                      strcmp(restored, original) == 0, "read back original cgroup membership");
    }
    if (nested_child)
        remove_owned_group(NESTED_CHILD(""));
    if (nested_parent)
        remove_owned_group(NESTED_PARENT(""));
    if (target)
        remove_owned_group(CLONE_INTO(""));
    if (limited)
        remove_owned_group(CHILD(""));
    if (before)
        remove_owned_group(PRE_ENABLE(""));
    remove_owned_group(owned_group);
unmount_cgroup:
    CHECK_CLEANUP(umount(cgroup_mount) == 0, "unmount private cgroup2");
remove_mountpoint:
    CHECK_CLEANUP(rmdir(cgroup_mount) == 0, "remove private cgroup2 mountpoint");
    TEST_DONE();
}
