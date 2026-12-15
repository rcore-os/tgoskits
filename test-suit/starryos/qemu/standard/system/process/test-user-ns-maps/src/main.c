#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static void require(int ok, const char *operation)
{
    if (!ok) {
        fprintf(stderr, "FAIL: %s (errno=%d)\n", operation, errno);
        exit(1);
    }
}

static void write_entry(const char *path, const char *value)
{
    int fd = open(path, O_WRONLY);
    require(fd >= 0, path);
    require(write(fd, value, strlen(value)) == (ssize_t)strlen(value), path);
    require(close(fd) == 0, path);
}

static void check_ids(uid_t uid, gid_t gid)
{
    uid_t ru, eu, su;
    gid_t rg, eg, sg;
    require(getresuid(&ru, &eu, &su) == 0, "getresuid");
    require(getresgid(&rg, &eg, &sg) == 0, "getresgid");
    require(getuid() == uid && geteuid() == uid && ru == uid && eu == uid && su == uid,
            "real, effective and saved UID");
    require(getgid() == gid && getegid() == gid && rg == gid && eg == gid && sg == gid,
            "real, effective and saved GID");
}

static void check_mapping(int uid_first)
{
    require(setgroups(0, NULL) == 0, "setgroups before unshare");
    require(unshare(CLONE_NEWUSER) == 0, "unshare user namespace");
    check_ids(65534, 65534);
    write_entry("/proc/self/setgroups", "deny");
    char buf[16] = {0};
    int fd = open("/proc/self/setgroups", O_RDONLY);
    require(fd >= 0, "open setgroups");
    require(read(fd, buf, sizeof(buf) - 1) > 0, "read setgroups");
    require(close(fd) == 0, "close setgroups");
    require(strcmp(buf, "deny\n") == 0 || strcmp(buf, "deny") == 0, "read back deny");

    const char *uid_map = "/proc/self/uid_map";
    const char *gid_map = "/proc/self/gid_map";
    write_entry(uid_first ? uid_map : gid_map, "0 0 1\n");
    check_ids(uid_first ? 0 : 65534, uid_first ? 65534 : 0);
    write_entry(uid_first ? gid_map : uid_map, "0 0 1\n");
    check_ids(0, 0);
    require(setgroups(0, NULL) == -1 && errno == EPERM, "deny blocks setgroups");
}

int main(void)
{
    require(unshare(0) == 0, "unshare no-op");
    require(unshare(0xdeadbeef) == -1 && errno == EINVAL, "invalid unshare flags");
    for (int uid_first = 0; uid_first <= 1; ++uid_first) {
        pid_t pid = fork();
        require(pid >= 0, "fork");
        if (pid == 0) {
            check_mapping(uid_first);
            _exit(0);
        }
        int status;
        require(waitpid(pid, &status, 0) == pid, "waitpid");
        require(WIFEXITED(status) && WEXITSTATUS(status) == 0,
                uid_first ? "UID first" : "GID first");
    }
    return 0;
}
