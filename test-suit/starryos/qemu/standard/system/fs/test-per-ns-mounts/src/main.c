#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define BUF_SIZE 65536
#define CWD_FIXTURE "/tmp/per-ns-mount-cwd"

static char *read_file(const char *path, char *buf, size_t size) {
    FILE *f = fopen(path, "r");
    if (!f) return NULL;
    size_t n = fread(buf, 1, size - 1, f);
    fclose(f);
    buf[n] = '\0';
    return buf;
}

static int hold_filesystem_context(void *argument)
{
    int *channel = argument;
    close(channel[1]);
    char byte;
    int result = read(channel[0], &byte, 1);
    close(channel[0]);
    return result < 0;
}

static int check_join(pid_t target)
{
    char path[64], cwd[128];
    snprintf(path, sizeof(path), "/proc/%d/ns", target);
    int original = open("/proc/self/ns/mnt", O_RDONLY | O_CLOEXEC);
    int ns_dir = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    int target_ns = ns_dir < 0 ? -1 : openat(ns_dir, "mnt", O_RDONLY | O_CLOEXEC);
    if (ns_dir >= 0)
        close(ns_dir);
    if (original < 0 || target_ns < 0 ||
        (mkdir(CWD_FIXTURE, 0755) < 0 && errno != EEXIST) || chdir(CWD_FIXTURE) < 0) {
        perror("prepare mount namespace join");
        return 0;
    }

    int channel[2];
    unsigned char *stack = malloc(1 << 20);
    if (!stack || pipe(channel) < 0) {
        perror("prepare shared filesystem context");
        return 0;
    }
    pid_t sharer = clone(hold_filesystem_context, stack + (1 << 20),
                         CLONE_FS | SIGCHLD, channel);
    close(channel[0]);
    errno = 0;
    int result = sharer > 0 && setns(target_ns, CLONE_NEWNS) == -1 && errno == EINVAL;
    close(channel[1]);
    if (sharer > 0) {
        int status;
        result &= waitpid(sharer, &status, 0) == sharer &&
                  WIFEXITED(status) && WEXITSTATUS(status) == 0;
    }
    free(stack);
    if (!result || !getcwd(cwd, sizeof(cwd)) || strcmp(cwd, CWD_FIXTURE) != 0) {
        fputs("FAIL: setns must reject a shared filesystem context without changing cwd\n", stderr);
        return 0;
    }

    char mounts[BUF_SIZE];
    int joined = setns(target_ns, CLONE_NEWNS) == 0;
    result = joined && getcwd(cwd, sizeof(cwd)) && strcmp(cwd, "/") == 0 &&
             read_file("/proc/self/mounts", mounts, sizeof(mounts)) &&
             strstr(mounts, "/mnt") != NULL;
    if (joined && setns(original, CLONE_NEWNS) < 0) {
        perror("restore original mount namespace");
        return 0;
    }
    if (!result) {
        fputs("FAIL: setns through a namespace fd must enter at its root\n", stderr);
        return 0;
    }

    int process = syscall(SYS_pidfd_open, target, 0);
    joined = process >= 0 && chdir(CWD_FIXTURE) == 0 &&
             setns(process, CLONE_NEWNS) == 0;
    result = joined && getcwd(cwd, sizeof(cwd)) && strcmp(cwd, "/") == 0;
    if (joined && setns(original, CLONE_NEWNS) < 0) {
        perror("restore mount namespace after pidfd setns");
        return 0;
    }
    if (!result)
        fputs("FAIL: setns through a pidfd must enter at the namespace root\n", stderr);
    if (process >= 0)
        close(process);
    close(target_ns);
    close(original);
    rmdir(CWD_FIXTURE);
    return result;
}

static int check_unshare_cwd(void)
{
    struct stat before, after;
    if ((mkdir(CWD_FIXTURE, 0755) < 0 && errno != EEXIST) ||
        chdir(CWD_FIXTURE) < 0 || stat(".", &before) < 0 ||
        mount("tmpfs", CWD_FIXTURE, "tmpfs", 0, NULL) < 0 ||
        unshare(CLONE_NEWNS) < 0 || stat(".", &after) < 0 ||
        before.st_dev != after.st_dev || before.st_ino != after.st_ino) {
        fputs("FAIL: unshare must preserve a cwd hidden by a covering mount\n", stderr);
        return 0;
    }
    return chdir("/") == 0 && umount(CWD_FIXTURE) == 0 && rmdir(CWD_FIXTURE) == 0;
}

static int check_chroot(void)
{
    struct stat cwd, root, current_cwd, current_root;
    if (stat(".", &cwd) == 0 && stat("/tmp", &root) == 0 &&
        chroot("/tmp") == 0 && stat(".", &current_cwd) == 0 &&
        stat("/", &current_root) == 0 &&
        cwd.st_dev == current_cwd.st_dev && cwd.st_ino == current_cwd.st_ino &&
        root.st_dev == current_root.st_dev && root.st_ino == current_root.st_ino)
        return 1;

    fputs("FAIL: chroot must change root and preserve cwd\n", stderr);
    return 0;
}

int main(void) {
    mkdir("/mnt", 0755);

    int ready_pipe[2];
    int release_pipe[2];
    if (pipe(ready_pipe) < 0 || pipe(release_pipe) < 0) {
        perror("pipe");
        return 1;
    }

    pid_t pid = fork();
    if (pid < 0) {
        perror("fork");
        return 1;
    }

    if (pid == 0) {
        close(ready_pipe[0]);
        close(release_pipe[1]);

        /* Child: unshare mount namespace */
        if (unshare(CLONE_NEWNS) < 0) {
            perror("unshare(CLONE_NEWNS)");
            _exit(1);
        }
        if (!check_unshare_cwd())
            _exit(1);

        /* Mount tmpfs at /mnt */
        if (mount("tmpfs", "/mnt", "tmpfs", 0, NULL) < 0) {
            perror("mount tmpfs /mnt");
            _exit(1);
        }

        /* Verify /mnt appears in child's /proc/self/mounts */
        char buf[BUF_SIZE];
        if (!read_file("/proc/self/mounts", buf, sizeof(buf))) {
            fprintf(stderr, "child: cannot read /proc/self/mounts\n");
            _exit(1);
        }

        if (strstr(buf, "/mnt") == NULL) {
            fprintf(stderr, "child: /mnt not in mounts after mount\n");
            _exit(1);
        }

        char ready = 'R';
        if (write(ready_pipe[1], &ready, 1) != 1) {
            perror("write mount-ready");
            _exit(1);
        }

        char release;
        if (read(release_pipe[0], &release, 1) != 1) {
            perror("read mount-release");
            _exit(1);
        }

        /* Tear the private mount down explicitly before process exit. */
        if (umount("/mnt") < 0) {
            perror("umount /mnt");
            _exit(1);
        }

        _exit(check_chroot() ? 0 : 1);
    }

    close(ready_pipe[1]);
    close(release_pipe[0]);

    char ready = 0;
    int child_ready = read(ready_pipe[0], &ready, 1) == 1 && ready == 'R';
    close(ready_pipe[0]);
    int parent_ok = child_ready;
    if (!child_ready) {
        fputs("FAIL: child did not finish its private mount setup\n", stderr);
    }

    /* Check isolation while the child mount is still alive. */
    if (parent_ok) {
        char buf[BUF_SIZE];
        if (!read_file("/proc/self/mounts", buf, sizeof(buf))) {
            fprintf(stderr, "parent: cannot read /proc/self/mounts\n");
            parent_ok = 0;
        } else if (strstr(buf, "/mnt") != NULL) {
            fprintf(stderr, "FAIL: /mnt leaked into parent namespace\n");
            parent_ok = 0;
        }
    }

    if (parent_ok)
        parent_ok = check_join(pid);

    /*
     * Once the ready byte has arrived, the child is blocked on release_pipe.
     * Always release it, even when the parent-side assertion failed, so a
     * diagnostic failure cannot turn into an unbounded waitpid hang.
     */
    if (child_ready && write(release_pipe[1], "R", 1) != 1) {
        perror("write mount-release");
        parent_ok = 0;
    }
    close(release_pipe[1]);

    int status;
    waitpid(pid, &status, 0);
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: child exited with status %d\n", status);
        parent_ok = 0;
    }
    if (!parent_ok)
        return 1;

    rmdir("/mnt");
    printf("TEST_PER_NS_MOUNTS_PASSED\n");
    return 0;
}
