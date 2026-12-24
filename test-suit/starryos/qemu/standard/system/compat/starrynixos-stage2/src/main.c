#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_mount
#define SYS_mount 165
#endif
#ifndef SYS_move_mount
#define SYS_move_mount 429
#endif
#ifndef SYS_fsopen
#define SYS_fsopen 430
#endif
#ifndef SYS_fsconfig
#define SYS_fsconfig 431
#endif
#ifndef SYS_fsmount
#define SYS_fsmount 432
#endif

#define FSOPEN_CLOEXEC 0x00000001
#define FSMOUNT_CLOEXEC 0x00000001
#define FSCONFIG_SET_FLAG 0
#define FSCONFIG_CMD_CREATE 6
#define MOVE_MOUNT_F_EMPTY_PATH 0x00000004

#define CGROUP_PROBE_PATH "/tmp/starrynixos-cgroup2"
#define CGROUP_MOUNT_OPTIONS "nsdelegate,memory_recursiveprot"
#define CGROUP_UNKNOWN_OPTION "not-a-cgroup2-option"

static int failures;

static void check(int condition, const char *message)
{
    if (condition) {
        printf("PASS: %s\n", message);
        return;
    }

    fprintf(stderr, "FAIL: %s: errno=%d (%s)\n", message, errno,
            strerror(errno));
    failures++;
}

static void check_directory(const char *path)
{
    struct stat metadata;

    errno = 0;
    int result = stat(path, &metadata);
    char message[128];
    snprintf(message, sizeof(message), "%s is a visible directory", path);
    check(result == 0 && S_ISDIR(metadata.st_mode), message);
}

static void check_pid1(void)
{
    char command[256];
    int fd;
    ssize_t length;

    errno = 0;
    fd = open("/proc/1/cmdline", O_RDONLY | O_CLOEXEC);
    check(fd >= 0, "PID 1 command line is accessible");
    if (fd < 0) {
        return;
    }

    errno = 0;
    length = read(fd, command, sizeof(command) - 1);
    check(length > 0, "PID 1 command line is non-empty");
    close(fd);
    if (length > 0) {
        command[length] = '\0';
        printf("OBSERVE: pid1_cmdline=%s\n", command);
    }
}

static void check_cgroup2_contract(const char *mount_label)
{
    char content[256];
    char message[160];
    int fd;
    ssize_t length;

    errno = 0;
    fd = open(CGROUP_PROBE_PATH "/cgroup.procs", O_RDONLY | O_CLOEXEC);
    snprintf(message, sizeof(message), "%s cgroup.procs is visible",
             mount_label);
    check(fd >= 0, message);
    if (fd >= 0) {
        errno = 0;
        length = read(fd, content, sizeof(content) - 1);
        snprintf(message, sizeof(message),
                 "%s cgroup.procs reports processes", mount_label);
        check(length > 0, message);
        if (length > 0) {
            content[length] = '\0';
            printf("OBSERVE: %s cgroup.procs=%s", mount_label, content);
        }
        close(fd);
    }
}

static void check_legacy_cgroup2_mount(void)
{
    errno = 0;
    long result = syscall(SYS_mount, "none", CGROUP_PROBE_PATH, "cgroup2", 0,
                          CGROUP_MOUNT_OPTIONS);
    check(result == 0, "SYS_mount accepts systemd cgroup2 options");
    if (result == 0) {
        check_cgroup2_contract("SYS_mount");
        errno = 0;
        check(umount2(CGROUP_PROBE_PATH, 0) == 0,
              "unmount SYS_mount cgroup2 hierarchy");
    }

    errno = 0;
    result = syscall(SYS_mount, "none", CGROUP_PROBE_PATH, "cgroup2", 0,
                     CGROUP_UNKNOWN_OPTION);
    int saved_errno = errno;
    if (result == 0) {
        umount2(CGROUP_PROBE_PATH, 0);
    }
    errno = saved_errno;
    check(result == -1 && saved_errno == EINVAL,
          "SYS_mount rejects an unknown cgroup2 option");
}

static void check_new_cgroup2_mount(void)
{
    int fsfd = syscall(SYS_fsopen, "cgroup2", FSOPEN_CLOEXEC);

    check(fsfd >= 0, "fsopen creates a cgroup2 context");
    if (fsfd < 0) {
        return;
    }

    errno = 0;
    check(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_FLAG, "nsdelegate", NULL,
                  0) == 0,
          "fsconfig accepts nsdelegate");

    errno = 0;
    check(syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_FLAG,
                  "memory_recursiveprot", NULL, 0) == 0,
          "fsconfig accepts memory_recursiveprot");

    errno = 0;
    long rejected =
        syscall(SYS_fsconfig, fsfd, FSCONFIG_SET_FLAG, CGROUP_UNKNOWN_OPTION,
                NULL, 0);
    int rejected_errno = errno;
    errno = rejected_errno;
    check(rejected == -1 && rejected_errno == EINVAL,
          "fsconfig rejects an unknown cgroup2 option");

    // Rejection does not consume the context; CREATE must remain usable.
    errno = 0;
    long created =
        syscall(SYS_fsconfig, fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0);
    check(created == 0, "fsconfig creates the configured cgroup2");
    if (created != 0) {
        close(fsfd);
        return;
    }

    errno = 0;
    int mountfd = syscall(SYS_fsmount, fsfd, FSMOUNT_CLOEXEC, 0);
    check(mountfd >= 0, "fsmount creates a detached cgroup2");
    if (mountfd < 0) {
        close(fsfd);
        return;
    }

    errno = 0;
    long attached = syscall(SYS_move_mount, mountfd, "", AT_FDCWD,
                            CGROUP_PROBE_PATH, MOVE_MOUNT_F_EMPTY_PATH);
    int attached_errno = errno;

    // Both handles pin the detached mount until after attachment.
    close(mountfd);
    close(fsfd);

    errno = attached_errno;
    check(attached == 0, "move_mount attaches the cgroup2");
    if (attached != 0) {
        return;
    }

    check_cgroup2_contract("new mount API");
    errno = 0;
    check(umount2(CGROUP_PROBE_PATH, 0) == 0,
          "unmount new mount API cgroup2 hierarchy");
}

static void check_cgroup2(void)
{
    if (mkdir(CGROUP_PROBE_PATH, 0755) != 0 && errno != EEXIST) {
        check(0, "create cgroup2 probe mountpoint");
        return;
    }

    check_legacy_cgroup2_mount();
    check_new_cgroup2_mount();
    rmdir(CGROUP_PROBE_PATH);
}

int main(void)
{
    check_pid1();
    check_directory("/proc");
    check_directory("/sys");
    check_directory("/dev");
    check_directory("/run");
    check_cgroup2();

    if (failures != 0) {
        fprintf(stderr, "STARRY_NIXOS_BASELINE_PROBES_FAILED: %d checks\n",
                failures);
        return 1;
    }

    puts("STARRY_NIXOS_BASELINE_PROBES_PASSED");
    return 0;
}
