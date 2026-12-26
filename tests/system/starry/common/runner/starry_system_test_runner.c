#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "starry_cgroup_fixture.h"
#include "test_status.h"

#define TEST_DIRECTORY "/usr/bin/starry-test-suit"
#define CASE_PATH_CAPACITY 512
#define CASE_WORKSPACE_TEMPLATE "/tmp/starry-case-XXXXXX"
#define CASE_WORKSPACE_ENV "STARRY_TEST_TMPDIR"
#define LTP_SYSCALLS_PREFIX "ltp-syscalls-"
#define DEFAULT_CASE_TIMEOUT_SECONDS 120
#define EXT4_INODE_UNIQUE_TIMEOUT_SECONDS 240
#define NAMESPACE_CLEANUP_TIMEOUT_SECONDS 30
#define NAMESPACE_WAIT_NO_CHILD (-2)
#define SUPERVISOR_STACK_SIZE (64U * 1024U)
#define WAIT_POLL_NANOSECONDS (10L * 1000L * 1000L)

struct case_args {
    const char *path;
    const char *workspace;
    int output_fd;
    int live_control;
};

enum test_phase {
    TEST_PHASE_NONE,
    TEST_PHASE_NATIVE_C,
    TEST_PHASE_LTP_SYSCALLS,
};

static int exit_status_from_wait_status(int status);

static int timespec_reached(struct timespec now, struct timespec deadline)
{
    return now.tv_sec > deadline.tv_sec ||
           (now.tv_sec == deadline.tv_sec && now.tv_nsec >= deadline.tv_nsec);
}

static unsigned case_timeout_seconds(const char *name)
{
    if (strcmp(name, "test-ext4-inode-unique") == 0) {
        return EXT4_INODE_UNIQUE_TIMEOUT_SECONDS;
    }
    return DEFAULT_CASE_TIMEOUT_SECONDS;
}

static int wait_for_namespace_init(pid_t namespace_init, int *status,
                                   unsigned timeout_seconds)
{
    struct timespec deadline;
    if (clock_gettime(CLOCK_MONOTONIC, &deadline) != 0) {
        perror("read system test timeout clock");
        return -1;
    }
    deadline.tv_sec += (time_t)timeout_seconds;

    for (;;) {
        pid_t reaped = waitpid(namespace_init, status, WNOHANG);
        if (reaped == namespace_init) {
            return 1;
        }
        if (reaped < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == ECHILD) {
                return NAMESPACE_WAIT_NO_CHILD;
            }
            perror("wait system test PID namespace");
            return -1;
        }

        struct timespec now;
        if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
            perror("read system test timeout clock");
            return -1;
        }
        if (timespec_reached(now, deadline)) {
            return 0;
        }

        const struct timespec pause = {
            .tv_sec = 0,
            .tv_nsec = WAIT_POLL_NANOSECONDS,
        };
        if (nanosleep(&pause, NULL) != 0 && errno != EINTR) {
            perror("sleep while waiting for system test PID namespace");
            return -1;
        }
    }
}

static int kill_and_reap_namespace_init(pid_t namespace_init)
{
    if (kill(namespace_init, SIGKILL) != 0 && errno != ESRCH) {
        perror("kill system test PID namespace");
        return -1;
    }

    int status;
    int wait_result =
        wait_for_namespace_init(namespace_init, &status,
                                NAMESPACE_CLEANUP_TIMEOUT_SECONDS);
    if (wait_result == 1) {
        return 0;
    }
    if (wait_result == 0) {
        fprintf(stderr,
                "STARRY_SYSTEM_TEST_CLEANUP_TIMEOUT: namespace_pid=%d timeout_s=%u\n",
                namespace_init, NAMESPACE_CLEANUP_TIMEOUT_SECONDS);
    } else if (wait_result == NAMESPACE_WAIT_NO_CHILD) {
        fprintf(stderr, "cannot confirm PID namespace %d was reaped: %s\n",
                namespace_init, strerror(ECHILD));
    }
    return -1;
}

static int redirect_output(int output_fd)
{
    if (output_fd < 0) {
        return 0;
    }
    /* Keep the source distinct from stdout/stderr even if the runner started
     * with a closed standard descriptor. dup2 must also clear CLOEXEC. */
    int fd = fcntl(output_fd, F_DUPFD_CLOEXEC, STDERR_FILENO + 1);
    if (fd < 0) {
        perror("duplicate system test output");
        return -1;
    }
    if (dup2(fd, STDOUT_FILENO) < 0 || dup2(fd, STDERR_FILENO) < 0) {
        perror("redirect system test output");
        close(fd);
        return -1;
    }
    close(fd);
    return 0;
}

/* Only an explicitly selected child inherits this channel. Its normal output
 * remains captured, while protocol messages retain the original stdout. */
static int prepare_live_control(int enabled)
{
    if (unsetenv("STARRY_TEST_CONTROL_FD") != 0) {
        perror("clear inherited system test control channel");
        _exit(STARRY_TEST_STATUS_CLEANUP_FAILED);
    }
    if (!enabled) return -1;
    int fd = fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, STDERR_FILENO + 1);
    if (fd < 0) {
        perror("duplicate system test control channel");
        _exit(STARRY_TEST_STATUS_CLEANUP_FAILED);
    }
    char value[32];
    int length = snprintf(value, sizeof(value), "%d", fd);
    if (length < 0 || (size_t)length >= sizeof(value) ||
        setenv("STARRY_TEST_CONTROL_FD", value, 1) != 0 ||
        fcntl(fd, F_SETFD, 0) != 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        perror("prepare system test control channel");
        _exit(STARRY_TEST_STATUS_CLEANUP_FAILED);
    }
    return fd;
}

static int supervise_case_namespace(void *opaque)
{
    const struct case_args *args = opaque;
    if (setsid() < 0) {
        perror("setsid system test namespace");
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
    if (mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) {
        perror("make system test mounts private");
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
    if (umount2("/proc", MNT_DETACH) != 0) {
        perror("detach inherited system test procfs");
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
    if (mount("proc", "/proc", "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) != 0) {
        perror("mount system test procfs");
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }

    pid_t child = fork();
    if (child < 0) {
        perror("fork system test");
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
    if (child == 0) {
        int control_fd = prepare_live_control(args->live_control);
        if (redirect_output(args->output_fd) != 0) {
            if (control_fd >= 0) close(control_fd);
            _exit(STARRY_TEST_STATUS_CLEANUP_FAILED);
        }
        if (setenv(CASE_WORKSPACE_ENV, args->workspace, 1) != 0) {
            perror("set system test workspace");
            _exit(STARRY_TEST_STATUS_CLEANUP_FAILED);
        }
        execl(args->path, args->path, (char *)NULL);
        int saved = errno;
        if (control_fd >= 0) close(control_fd);
        errno = saved;
        perror("exec system test");
        _exit(STARRY_TEST_STATUS_EXEC_FAILED);
    }

    int status;
    for (;;) {
        pid_t reaped = waitpid(child, &status, 0);
        if (reaped == child) {
            return exit_status_from_wait_status(status);
        }
        if (reaped < 0 && errno == EINTR) {
            continue;
        }
        perror("wait system test");
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
}

static int exit_status_from_wait_status(int status)
{
    if (WIFEXITED(status)) {
        return WEXITSTATUS(status);
    }
    if (WIFSIGNALED(status)) {
        return STARRY_TEST_STATUS_SIGNAL_BASE + WTERMSIG(status);
    }
    return STARRY_TEST_STATUS_CLEANUP_FAILED;
}

static int run_isolated_case(const char *path, int output_fd,
                             unsigned timeout_seconds, int live_control)
{
    void *case_stack = malloc(SUPERVISOR_STACK_SIZE);
    if (case_stack == NULL) {
        perror("allocate system test namespace-init stack");
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
    char workspace[] = CASE_WORKSPACE_TEMPLATE;
    if (mkdtemp(workspace) == NULL) {
        perror("create system test workspace");
        free(case_stack);
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
    struct case_args args = {
        .path = path,
        .workspace = workspace,
        .output_fd = output_fd,
        .live_control = live_control,
    };
    pid_t namespace_init = clone(supervise_case_namespace,
                                 (char *)case_stack + SUPERVISOR_STACK_SIZE,
                                 CLONE_NEWPID | CLONE_NEWNS | SIGCHLD, &args);
    int result = STARRY_TEST_STATUS_CLEANUP_FAILED;
    int namespace_gone = 1;
    if (namespace_init < 0) {
        perror("clone system test PID namespace");
    } else {
        int status;
        int wait_result =
            wait_for_namespace_init(namespace_init, &status, timeout_seconds);
        if (wait_result == 1) {
            result = exit_status_from_wait_status(status);
        } else if (wait_result == NAMESPACE_WAIT_NO_CHILD) {
            /* Do not signal a PID we no longer know to be our child. */
            namespace_gone = 0;
            fprintf(stderr, "cannot confirm PID namespace %d was reaped: %s\n",
                    namespace_init, strerror(ECHILD));
        } else {
            if (wait_result == 0) {
                result = STARRY_TEST_STATUS_TIMEOUT;
                fprintf(stderr,
                        "STARRY_SYSTEM_TEST_TIMEOUT: %s timeout_s=%u case_cleanup=unconfirmed\n",
                        path, timeout_seconds);
            }
            namespace_gone = kill_and_reap_namespace_init(namespace_init) == 0;
        }
    }
    free(case_stack);

    /* The suite owns the directory, but the case owns its contents. Do not
     * recursively delete leaked files or touch a directory still in use by
     * an unreaped namespace. A residual is evidence, not successful cleanup. */
    if (!namespace_gone) {
        fprintf(stderr,
                "STARRY_SYSTEM_TEST_CLEANUP_FAILED: %s workspace=%s status=%d "
                "namespace_pid=%d operation=reap error=namespace exit unconfirmed\n",
                path, workspace, result, namespace_init);
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
    if (rmdir(workspace) != 0) {
        int saved_errno = errno;
        fprintf(stderr,
                "STARRY_SYSTEM_TEST_CLEANUP_FAILED: %s workspace=%s status=%d "
                "operation=rmdir errno=%d (%s)\n",
                path, workspace, result, saved_errno, strerror(saved_errno));
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
    return result;
}

static int compare_names(const void *left, const void *right)
{
    const char *const *left_name = left;
    const char *const *right_name = right;

    int left_is_ltp = strncmp(*left_name, LTP_SYSCALLS_PREFIX,
                              strlen(LTP_SYSCALLS_PREFIX)) == 0;
    int right_is_ltp = strncmp(*right_name, LTP_SYSCALLS_PREFIX,
                               strlen(LTP_SYSCALLS_PREFIX)) == 0;
    if (left_is_ltp != right_is_ltp) {
        return left_is_ltp - right_is_ltp;
    }
    return strcmp(*left_name, *right_name);
}

static enum test_phase test_phase_for_name(const char *name)
{
    if (strncmp(name, LTP_SYSCALLS_PREFIX, strlen(LTP_SYSCALLS_PREFIX)) == 0) {
        return TEST_PHASE_LTP_SYSCALLS;
    }
    return TEST_PHASE_NATIVE_C;
}

static const char *test_phase_name(enum test_phase phase)
{
    switch (phase) {
    case TEST_PHASE_NATIVE_C:
        return "native-c";
    case TEST_PHASE_LTP_SYSCALLS:
        return "ltp-syscalls";
    case TEST_PHASE_NONE:
        break;
    }
    return "none";
}

static void free_test_names(char **names, size_t count)
{
    for (size_t index = 0; index < count; ++index) {
        free(names[index]);
    }
    free(names);
}

/* Only the sorted LTP suffix of the batch needs a runtest command. */
static int index_ltp_commands(char **names, size_t count, char **commands)
{
    FILE *file = fopen("/opt/ltp/Version", "r");
    if (!file) {
        perror("open LTP version");
        return -1;
    }
    char version[32];
    int valid = fgets(version, sizeof(version), file) &&
                strcspn(version, "\r\n") == 8 && !strncmp(version, "20260529", 8) &&
                fgetc(file) == EOF && !ferror(file);
    fclose(file);
    if (!valid) {
        fprintf(stderr, "expected LTP version 20260529\n");
        return -1;
    }

    file = fopen("/opt/ltp/runtest/syscalls", "r");
    if (!file) {
        perror("open LTP syscall manifest");
        return -1;
    }
    char *line = NULL;
    size_t capacity = 0;
    int result = -1;
    while (getline(&line, &capacity, file) >= 0) {
        char *rest = NULL;
        char *id = strtok_r(line, " \t\r\n", &rest);
        if (!id || *id == '#')
            continue;
        char name[CASE_PATH_CAPACITY];
        int n = snprintf(name, sizeof(name), LTP_SYSCALLS_PREFIX "%s", id);
        if (n < 0 || (size_t)n >= sizeof(name))
            continue;
        const char *key = name;
        char **entry = bsearch(&key, names, count, sizeof(*names), compare_names);
        if (!entry)
            continue;

        size_t index = entry - names;
        if (rest) {
            rest += strspn(rest, " \t");
            rest[strcspn(rest, "\r\n")] = '\0';
        }
        if (commands[index] || !rest || !*rest) {
            fprintf(stderr, "duplicate or empty LTP runtest entry: %s\n", id);
            goto out;
        }
        commands[index] = strdup(rest);
        if (!commands[index])
            goto out;
    }
    if (!feof(file) || ferror(file))
        goto out;
    for (size_t i = 0; i < count; ++i) {
        if (!commands[i]) {
            fprintf(stderr, "missing LTP runtest entry: %s\n", names[i]);
            goto out;
        }
    }
    result = 0;
out:
    free(line);
    fclose(file);
    return result;
}

static int collect_test_names(char ***collected_names, size_t *count)
{
    *collected_names = NULL;
    *count = 0;
    DIR *directory = opendir(TEST_DIRECTORY);
    if (directory == NULL) {
        perror("open system test directory");
        return -1;
    }

    char **names = NULL;
    size_t capacity = 0;
    *count = 0;
    for (;;) {
        errno = 0;
        struct dirent *entry = readdir(directory);
        if (entry == NULL) {
            if (errno != 0) {
                perror("read system test directory");
                goto fail;
            }
            break;
        }
        if (entry->d_name[0] == '.') {
            continue;
        }
        /* Only executable regular files are members of the batch. Use the
         * same set for fixture selection, execution and the aborted count. */
        char path[CASE_PATH_CAPACITY];
        int length = snprintf(path, sizeof(path), "%s/%s", TEST_DIRECTORY,
                              entry->d_name);
        if (length < 0 || (size_t)length >= sizeof(path)) {
            fprintf(stderr, "system test path is too long: %s\n", entry->d_name);
            errno = ENAMETOOLONG;
            goto fail;
        }
        struct stat metadata;
        if (stat(path, &metadata) != 0 || !S_ISREG(metadata.st_mode) ||
            access(path, X_OK) != 0) {
            continue;
        }
        if (*count == capacity) {
            size_t next_capacity = capacity == 0 ? 16 : capacity * 2;
            if (next_capacity < capacity ||
                next_capacity > SIZE_MAX / sizeof(*names)) {
                errno = ENOMEM;
                perror("grow system test names");
                goto fail;
            }
            char **next_names = realloc(names, next_capacity * sizeof(*next_names));
            if (next_names == NULL) {
                perror("allocate system test names");
                goto fail;
            }
            names = next_names;
            capacity = next_capacity;
        }
        names[*count] = strdup(entry->d_name);
        if (names[*count] == NULL) {
            perror("copy system test name");
            goto fail;
        }
        *count += 1;
    }
    if (closedir(directory) != 0) {
        perror("close system test directory");
        free_test_names(names, *count);
        return -1;
    }
    if (*count > 1) {
        qsort(names, *count, sizeof(*names), compare_names);
    }
    *collected_names = names;
    return 0;

fail:
    {
        int saved_errno = errno;
        (void)closedir(directory);
        free_test_names(names, *count);
        errno = saved_errno;
        return -1;
    }
}

static struct timespec monotonic_now(void)
{
    struct timespec now = {0};
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
        perror("read system test monotonic clock");
    }
    return now;
}

static double elapsed_seconds(struct timespec start)
{
    struct timespec end = monotonic_now();
    time_t seconds = end.tv_sec - start.tv_sec;
    long nanoseconds = end.tv_nsec - start.tv_nsec;
    if (nanoseconds < 0) {
        seconds -= 1;
        nanoseconds += 1000000000L;
    }
    if (seconds < 0) {
        return 0.0;
    }
    return (double)seconds + (double)nanoseconds / 1000000000.0;
}

static int replay_output(int output_fd)
{
    struct stat metadata;
    if (fstat(output_fd, &metadata) != 0) {
        perror("size captured system test output");
        return -1;
    }
    /* If namespace reaping failed, a surviving writer may still share the
     * file offset. Replay a fixed snapshot without changing that offset. */
    char buffer[4096];
    for (off_t offset = 0; offset < metadata.st_size;) {
        off_t remaining = metadata.st_size - offset;
        size_t chunk = remaining < (off_t)sizeof(buffer) ? (size_t)remaining : sizeof(buffer);
        ssize_t length = pread(output_fd, buffer, chunk, offset);
        if (length < 0) {
            if (errno == EINTR) {
                continue;
            }
            perror("read captured system test output");
            return -1;
        }
        if (length == 0) {
            fprintf(stderr, "captured system test output truncated during replay\n");
            return -1;
        }
        if (fwrite(buffer, 1, (size_t)length, stdout) != (size_t)length) {
            perror("replay captured system test output");
            return -1;
        }
        offset += length;
    }
    if (fflush(stdout) == EOF) {
        perror("flush captured system test output");
        return -1;
    }
    return 0;
}

int main(int argc, char **argv)
{
    int capture_failures = 0;
    const char *control_case = NULL;
    for (int index = 1; index < argc; ++index) {
        if (strcmp(argv[index], "--capture-failures") == 0 && !capture_failures) {
            capture_failures = 1;
        } else if (strcmp(argv[index], "--live-control") == 0 &&
                   control_case == NULL && index + 1 < argc) {
            control_case = argv[++index];
            if (*control_case != '\0' && strchr(control_case, '/') == NULL)
                continue;
            fprintf(stderr, "live control requires a system test program name\n");
            return 2;
        } else {
            fprintf(stderr, "usage: %s [--capture-failures] [--live-control program]\n", argv[0]);
            return 2;
        }
    }
    int output_fd = -1;
    if (capture_failures != 0) {
        /* A writable capture file on /tmp prevents the tests themselves from
         * remounting that filesystem read-only. Keep output off tested mounts. */
        output_fd = memfd_create("starry-system-test-output", MFD_CLOEXEC);
        if (output_fd < 0) {
            perror("create system test output");
            printf("STARRY_GROUPED_TEST_FAILED: unable to capture system test output\n");
            return STARRY_TEST_STATUS_CLEANUP_FAILED;
        }
    }

    size_t name_count = 0;
    char **names = NULL;
    if (collect_test_names(&names, &name_count) != 0) {
        if (output_fd >= 0) {
            close(output_fd);
        }
        printf("STARRY_GROUPED_TEST_FAILED: unable to collect system tests\n");
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    }
    int total = 0;
    int passed = 0;
    int failed = 0;
    enum test_phase current_phase = TEST_PHASE_NONE;
    struct timespec suite_start = monotonic_now();

    char **commands = NULL;
    int fixture_failed = prepare_cgroup_fixture(names, name_count) != 0;
    int suite_status = fixture_failed ? STARRY_TEST_STATUS_CLEANUP_FAILED :
                                       STARRY_TEST_STATUS_PASS;
    for (size_t index = 0; index < name_count && !fixture_failed; ++index) {
        char path[CASE_PATH_CAPACITY];
        /* The path length was checked during discovery. */
        snprintf(path, sizeof(path), "%s/%s", TEST_DIRECTORY, names[index]);

        enum test_phase next_phase = test_phase_for_name(names[index]);
        if (next_phase != current_phase) {
            if (current_phase != TEST_PHASE_NONE) {
                printf("STARRY_SYSTEM_PHASE_END: %s\n",
                       test_phase_name(current_phase));
            }
            current_phase = next_phase;
            printf("STARRY_SYSTEM_PHASE_BEGIN: %s\n",
                   test_phase_name(current_phase));
            fflush(stdout);
            if (next_phase == TEST_PHASE_LTP_SYSCALLS) {
                commands = calloc(name_count, sizeof(*commands));
                if (!commands || index_ltp_commands(names + index, name_count - index,
                                                     commands + index) != 0) {
                    suite_status = STARRY_TEST_STATUS_FAIL;
                    break;
                }
            }
        }

        if (commands && setenv("STARRY_LTP_COMMAND", commands[index], 1) != 0) {
            perror("set LTP command");
            suite_status = STARRY_TEST_STATUS_FAIL;
            break;
        }
        total += 1;
        struct timespec start = monotonic_now();
        printf("STARRY_SYSTEM_TEST_BEGIN: %s\n", path);
        fflush(stdout);
        unsigned timeout_seconds = case_timeout_seconds(names[index]);
        int live_control = control_case != NULL && strcmp(names[index], control_case) == 0;
        int exit_status = STARRY_TEST_STATUS_CLEANUP_FAILED;
        /* Do not replay stale output if resetting capture failed. */
        int output_ready = output_fd < 0 ||
                           (ftruncate(output_fd, 0) == 0 &&
                            lseek(output_fd, 0, SEEK_SET) >= 0);
        if (output_ready) {
            exit_status = run_isolated_case(path, output_fd, timeout_seconds, live_control);
        } else {
            perror("reset system test output");
        }
        double elapsed = elapsed_seconds(start);

        /* The wrapper owns LTP skip/completion policy; preserve its exit
         * status and replay TPASS evidence even for successful LTP tests. */
        if (output_fd >= 0 && output_ready &&
            (exit_status != STARRY_TEST_STATUS_PASS ||
             current_phase == TEST_PHASE_LTP_SYSCALLS)) {
            if (replay_output(output_fd) != 0) {
                fprintf(stderr,
                        "STARRY_SYSTEM_TEST_CLEANUP_FAILED: %s status=%d operation=replay_output\n",
                        path, exit_status);
                exit_status = STARRY_TEST_STATUS_CLEANUP_FAILED;
            }
        }
        if (exit_status == STARRY_TEST_STATUS_PASS) {
            passed += 1;
            printf("STARRY_SYSTEM_TEST_PASSED: %s elapsed_s=%.3f\n", path,
                   elapsed);
        } else {
            failed += 1;
            printf("STARRY_SYSTEM_TEST_FAILED: %s status=%d elapsed_s=%.3f\n",
                   path, exit_status, elapsed);
        }
        fflush(stdout);
        if (exit_status != STARRY_TEST_STATUS_PASS) {
            /* Namespace/workspace cleanup does not prove that global kernel
             * state was restored. Do not start another case on this boot. */
            suite_status = exit_status;
            break;
        }
    }
    if (commands)
        free_test_names(commands, name_count);
    free_test_names(names, name_count);
    if (current_phase != TEST_PHASE_NONE) {
        printf("STARRY_SYSTEM_PHASE_END: %s\n", test_phase_name(current_phase));
    }
    if (output_fd >= 0) {
        close(output_fd);
    }

    if (suite_status != STARRY_TEST_STATUS_PASS) {
        printf("STARRY_SYSTEM_TEST_ABORTED: status=%d not_run=%zu reason=%s\n",
               suite_status, name_count - (size_t)total,
               fixture_failed ? "fixture preparation failed" : "case failed");
    }
    printf("STARRY_SYSTEM_TEST_SUMMARY: total=%d passed=%d failed=%d elapsed_s=%.3f\n",
           total, passed, failed, elapsed_seconds(suite_start));
    if (suite_status != STARRY_TEST_STATUS_PASS) {
        printf("STARRY_GROUPED_TEST_FAILED: %s\n",
               fixture_failed ? "cgroup fixture preparation failed" :
                                "one or more system tests failed");
        return suite_status;
    }
    if (total == 0) {
        printf("STARRY_GROUPED_TEST_FAILED: no system tests found\n");
        return STARRY_TEST_STATUS_FAIL;
    }
    printf("STARRY_GROUPED_TESTS_PASSED\n");
    return STARRY_TEST_STATUS_PASS;
}
