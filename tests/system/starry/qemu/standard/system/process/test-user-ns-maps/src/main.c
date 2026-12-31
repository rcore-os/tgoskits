#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef STATX_UID
#include <linux/stat.h>
#endif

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

static void check_owner(const char *path, uid_t uid, gid_t gid)
{
    struct stat st;
    struct statx sx;
    unsigned int mask = STATX_UID | STATX_GID;
    require(stat(path, &st) == 0, path);
    require(syscall(SYS_statx, AT_FDCWD, path, 0, mask, &sx) == 0, "statx net report");
    require((sx.stx_mask & mask) == mask, "statx returned both owner IDs");
    if (st.st_uid != uid || st.st_gid != gid || sx.stx_uid != uid || sx.stx_gid != gid) {
        fprintf(stderr, "FAIL: %s owner stat %u:%u statx %u:%u expected %u:%u\n",
                path, st.st_uid, st.st_gid, sx.stx_uid, sx.stx_gid, uid, gid);
        exit(1);
    }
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
    /* The inherited network still belongs to the initial user namespace. */
    check_owner("/proc/self/net/dev", uid, gid);
}

static void check_mapping(int uid_first)
{
    require(setgroups(0, NULL) == 0, "setgroups before unshare");
    require(unshare(CLONE_NEWUSER) == 0, "unshare user namespace");
    check_ids(65534, 65534);
    write_entry("/proc/self/setgroups", "deny\n");
    char buf[16] = {0};
    int fd = open("/proc/self/setgroups", O_RDONLY);
    require(fd >= 0, "open setgroups");
    require(read(fd, buf, sizeof(buf) - 1) > 0, "read setgroups");
    require(close(fd) == 0, "close setgroups");
    require(strcmp(buf, "deny\n") == 0, "read back deny");

    const char *uid_map = "/proc/self/uid_map";
    const char *gid_map = "/proc/self/gid_map";
    write_entry(uid_first ? uid_map : gid_map, "0 0 1\n");
    check_ids(uid_first ? 0 : 65534, uid_first ? 65534 : 0);
    write_entry(uid_first ? gid_map : uid_map, "0 0 1\n");
    check_ids(0, 0);
    require(setgroups(0, NULL) == -1 && errno == EPERM, "deny blocks setgroups");
}

static void check_net_owner(void)
{
    int channel[2];
    require(socketpair(AF_UNIX, SOCK_STREAM, 0, channel) == 0, "net namespace sync");
    pid_t pid = fork();
    require(pid >= 0, "fork net namespace");
    char token;
    if (pid == 0) {
        require(close(channel[0]) == 0, "close parent endpoint");
        for (int i = 0; i < 2; ++i) {
            require(unshare(CLONE_NEWNET | (i == 0 ? CLONE_NEWUSER : 0)) == 0,
                    "unshare net namespace");
            require(write(channel[1], "r", 1) == 1, "publish net namespace");
            require(read(channel[1], &token, 1) == 1, "wait for parent");
        }
        check_owner("/proc/self/net/dev", 0, 0);
        _exit(0);
    }

    require(close(channel[1]) == 0, "close child endpoint");
    require(read(channel[0], &token, 1) == 1, "wait for unmapped net namespace");
    char path[64];
    snprintf(path, sizeof(path), "/proc/%d/uid_map", pid);
    write_entry(path, "0 1000 1\n");
    snprintf(path, sizeof(path), "/proc/%d/gid_map", pid);
    write_entry(path, "0 2000 1\n");

    /* The first network namespace predates both maps, even on first lookup. */
    snprintf(path, sizeof(path), "/proc/%d/net/dev", pid);
    int old = open(path, O_RDONLY);
    struct stat before, after;
    require(old >= 0 && fstat(old, &before) == 0, "stat original net/dev");
    require(before.st_uid == 0 && before.st_gid == 0, "unmapped net owner");
    require(write(channel[0], "c", 1) == 1, "request mapped net namespace");
    require(read(channel[0], &token, 1) == 1, "wait for mapped net namespace");

    const char *const reports[] = {"arp", "dev", "snmp"};
    for (size_t i = 0; i < sizeof(reports) / sizeof(reports[0]); ++i) {
        snprintf(path, sizeof(path), "/proc/%d/net/%s", pid, reports[i]);
        check_owner(path, 1000, 2000);
    }
    require(fstat(old, &after) == 0 && after.st_ino == before.st_ino &&
            after.st_uid == 0 && after.st_gid == 0, "open net/dev keeps its original owner");
    require(close(old) == 0, "close original net/dev");
    require(write(channel[0], "d", 1) == 1, "release net observer");
    require(close(channel[0]) == 0, "close net namespace sync");
    int status;
    require(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
            "net namespace child");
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
    check_net_owner();
    return 0;
}
