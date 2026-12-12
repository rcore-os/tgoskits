#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <linux/mount.h>
#include <unistd.h>

#define CGROUP_PROBE_PATH "/tmp/starrynixos-cgroup2"
#define CGROUP_SECOND_PATH "/tmp/starrynixos-cgroup2-second"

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

static void check_cgroup2_options(int delegate, int recursive)
{
    FILE *mounts = fopen("/proc/self/mountinfo", "r");
    check(mounts != NULL, "open mountinfo for cgroup2 options");
    if (mounts == NULL)
        return;
    char line[1024];
    int found = 0;
    while (fgets(line, sizeof(line), mounts)) {
        if (strstr(line, " " CGROUP_PROBE_PATH " ") && strstr(line, " - cgroup2 ")) {
            found = (strstr(line, ",nsdelegate") != NULL) == delegate &&
                    (strstr(line, ",memory_recursiveprot") != NULL) == recursive;
            break;
        }
    }
    fclose(mounts);
    check(found, "mountinfo reflects committed cgroup2 options");
}

static void check_cgroup2_superblock(void)
{
    if (mkdir(CGROUP_SECOND_PATH, 0755) != 0 && errno != EEXIST) {
        check(0, "create second cgroup2 mountpoint");
        return;
    }
    if (mount("cgroup2", CGROUP_SECOND_PATH, "cgroup2", MS_RDONLY | MS_NODEV, "nsdelegate") != 0) {
        check(0, "mount second cgroup2 view");
        rmdir(CGROUP_SECOND_PATH);
        return;
    }
    struct stat first, second;
    check(stat(CGROUP_PROBE_PATH, &first) == 0 && stat(CGROUP_SECOND_PATH, &second) == 0 &&
          first.st_dev == second.st_dev, "cgroup2 views share a superblock device");
    errno = 0;
    int restricted = open(CGROUP_SECOND_PATH "/cgroup.procs", O_WRONLY | O_CLOEXEC);
    check(restricted == -1 && errno == EROFS, "second cgroup2 mount is locally readonly");
    if (restricted >= 0)
        close(restricted);
    int writer = open(CGROUP_PROBE_PATH "/cgroup.procs", O_WRONLY | O_CLOEXEC);
    check(writer >= 0, "open a writer on the first cgroup2 mount");
    if (writer >= 0) {
        errno = 0;
        check(mount(NULL, CGROUP_SECOND_PATH, NULL, MS_REMOUNT | MS_RDONLY, NULL) == -1 &&
              errno == EBUSY, "writer on the first cgroup2 mount blocks readonly remount");
        close(writer);
    }
    check(mount(NULL, CGROUP_SECOND_PATH, NULL, MS_REMOUNT | MS_RDONLY, NULL) == 0,
          "remount cgroup2 readonly after closing its last writer");
    errno = 0;
    writer = open(CGROUP_PROBE_PATH "/cgroup.procs", O_WRONLY | O_CLOEXEC);
    check(writer == -1 && errno == EROFS, "first cgroup2 view observes readonly superblock");
    if (writer >= 0)
        close(writer);
    check(umount2(CGROUP_SECOND_PATH, 0) == 0, "unmount second cgroup2 view");
    check(mount("cgroup2", CGROUP_SECOND_PATH, "cgroup2", 0, "nsdelegate") == 0,
          "acquire a writable view of a readonly cgroup2 superblock");
    check(mount(NULL, CGROUP_PROBE_PATH, NULL, MS_REMOUNT, "nsdelegate") == 0,
          "restore writable cgroup2 superblock");
    writer = open(CGROUP_SECOND_PATH "/cgroup.procs", O_WRONLY | O_CLOEXEC);
    check(writer >= 0, "writable view follows the shared superblock back to read-write");
    if (writer >= 0)
        close(writer);
    check(umount2(CGROUP_SECOND_PATH, 0) == 0, "unmount writable cgroup2 view");
    rmdir(CGROUP_SECOND_PATH);
}

static void check_cgroup2(void)
{
    char content[256];
    int fd;
    ssize_t length;

    if (mkdir(CGROUP_PROBE_PATH, 0755) != 0 && errno != EEXIST) {
        check(0, "create cgroup2 probe mountpoint");
        return;
    }

    errno = 0;
    if (mount("cgroup2", CGROUP_PROBE_PATH, "cgroup2",
              MS_NOSUID | MS_NODEV | MS_NOEXEC,
              "nsdelegate,memory_recursiveprot") != 0) {
        check(0, "mount cgroup2 hierarchy");
        return;
    }
    check(1, "mount cgroup2 hierarchy");

    errno = 0;
    int invalid = mount("cgroup2", CGROUP_PROBE_PATH, "cgroup2", 0,
                        "memory_recursiveprot,unknown");
    check(invalid == -1 && errno == EINVAL, "reject an unknown cgroup2 option");
    if (invalid == 0) {
        umount2(CGROUP_PROBE_PATH, 0);
    }
    check_cgroup2_options(1, 1);
    check(mount(NULL, CGROUP_PROBE_PATH, NULL, MS_REMOUNT, "memory_recursiveprot") == 0,
          "replace cgroup2 options with legacy remount");
    check_cgroup2_options(0, 1);
    fd = syscall(SYS_fspick, AT_FDCWD, CGROUP_PROBE_PATH, FSPICK_CLOEXEC);
    check(fd >= 0, "pick cgroup2 for reconfiguration");
    if (fd >= 0) {
        check(syscall(SYS_fsconfig, fd, FSCONFIG_SET_FLAG, "nsdelegate", NULL, 0) == 0,
              "stage cgroup2 option");
        check_cgroup2_options(0, 1);
        check(syscall(SYS_fsconfig, fd, FSCONFIG_CMD_RECONFIGURE, NULL, NULL, 0) == 0,
              "commit cgroup2 options");
        close(fd);
        check_cgroup2_options(1, 0);
    }

    check_cgroup2_superblock();

    errno = 0;
    fd = open(CGROUP_PROBE_PATH "/cgroup.procs", O_RDONLY | O_CLOEXEC);
    check(fd >= 0, "cgroup2 cgroup.procs is visible");
    if (fd >= 0) {
        errno = 0;
        length = read(fd, content, sizeof(content) - 1);
        check(length > 0, "cgroup2 cgroup.procs reports processes");
        if (length > 0) {
            content[length] = '\0';
            printf("OBSERVE: cgroup.procs=%s", content);
        }
        close(fd);
    }

    errno = 0;
    check(umount2(CGROUP_PROBE_PATH, 0) == 0, "unmount cgroup2 hierarchy");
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
