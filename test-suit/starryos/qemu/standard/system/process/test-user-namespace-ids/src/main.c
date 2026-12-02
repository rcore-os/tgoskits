#define _GNU_SOURCE
#include "test_framework.h"
#include <fcntl.h>
#include <sched.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static int credential_pair[2] = {-1, -1};
static pid_t credential_owner;

static void check_socket_ids(unsigned uid, unsigned gid)
{
    struct ucred peer = {0};
    socklen_t length = sizeof(peer);
    CHECK_RET(syscall(SYS_getsockopt, credential_pair[0], SOL_SOCKET, SO_PEERCRED,
                      &peer, &length), 0, "query mapped peer credentials");
    CHECK(length == sizeof(peer) && peer.pid == credential_owner && peer.uid == uid && peer.gid == gid,
          "peer identities are projected into the receiving namespace");
    CHECK_RET(send(credential_pair[0], "x", 1, 0), 1, "send implicit Unix credentials");
    char value;
    struct iovec data = {.iov_base = &value, .iov_len = 1};
    union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(struct ucred))]; } control = {0};
    struct msghdr message = {.msg_iov = &data, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes)};
    CHECK_RET(syscall(SYS_recvmsg, credential_pair[1], &message, MSG_DONTWAIT), 1,
              "receive implicit Unix credentials");
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    int valid = header && header->cmsg_level == SOL_SOCKET && header->cmsg_type == SCM_CREDENTIALS &&
                header->cmsg_len == CMSG_LEN(sizeof(peer));
    if (valid) memcpy(&peer, CMSG_DATA(header), sizeof(peer));
    CHECK(valid && peer.pid == getpid() && peer.uid == uid && peer.gid == gid,
          "ancillary identities are projected into the receiving namespace");
}

static int write_text(const char *path, const char *text)
{
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    ssize_t count = write(fd, text, strlen(text));
    int error = errno;
    close(fd);
    errno = error;
    return count == (ssize_t)strlen(text) ? 0 : -1;
}

static void check_id_map_fd(int fd, unsigned inside, unsigned outside, unsigned expected_count)
{
    char buffer[128];
    unsigned got_inside = 0, got_outside = 0, count = 0;
    ssize_t length = read(fd, buffer, sizeof(buffer) - 1);
    if (length > 0) buffer[length] = 0;
    CHECK(length > 0 && sscanf(buffer, "%u %u %u", &got_inside, &got_outside, &count) == 3 &&
          got_inside == inside && got_outside == outside && count == expected_count,
          "proc map read uses the opened target and observer namespace");
}

static void check_initial_map(const char *kind, unsigned outside)
{
    char path[64];
    snprintf(path, sizeof(path), "/proc/%d/%s_map", credential_owner, kind);
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    CHECK(fd >= 0, "open an initial namespace map from a partial observer");
    if (fd >= 0) {
        check_id_map_fd(fd, 0, outside, UINT32_MAX);
        close(fd);
    }
}

static void check_ids(unsigned uid, unsigned gid)
{
    CHECK((unsigned)syscall(SYS_getuid) == uid && (unsigned)syscall(SYS_geteuid) == uid,
          "real and effective UIDs are projected into the current namespace");
    CHECK((unsigned)syscall(SYS_getgid) == gid && (unsigned)syscall(SYS_getegid) == gid,
          "real and effective GIDs are projected independently");
    uid_t real, effective, saved;
    CHECK_RET(syscall(SYS_getresuid, &real, &effective, &saved), 0, "getresuid");
    CHECK(real == uid && effective == uid && saved == uid, "saved UID is projected");
    CHECK_RET(syscall(SYS_getresgid, &real, &effective, &saved), 0, "getresgid");
    CHECK(real == gid && effective == gid && saved == gid, "saved GID is projected");
    CHECK((unsigned)syscall(SYS_setfsuid, -1) == uid, "setfsuid query projects the previous ID");
    CHECK((unsigned)syscall(SYS_setfsgid, -1) == gid, "setfsgid query projects the previous ID");
    gid_t group = 0;
    CHECK(syscall(SYS_getgroups, 1, &group) == 1 && group == gid,
          "supplementary GIDs are projected independently");
    check_socket_ids(uid, gid);
}

static void run_mapping_case(void)
{
    CHECK_RET(syscall(SYS_unshare, CLONE_NEWUSER), 0, "create a user namespace");
    check_ids(65534, 65534);
    gid_t initial_group = 0;
    CHECK_ERR(syscall(SYS_setgroups, 1, &initial_group), EPERM,
              "an uninitialized GID map disables supplementary group changes");
    CHECK_ERR(write_text("/proc/self/uid_map", "1000 0 0\n"), EINVAL,
              "a zero-sized ID extent is rejected before publication");
    CHECK_RET(write_text("/proc/self/uid_map", "1000 0 1\n"), 0,
              "map namespace UID 1000 to initial UID zero");
    check_initial_map("uid", 1000);
    check_ids(1000, 65534);
    CHECK_ERR(write_text("/proc/self/uid_map", "2000 0 1\n"), EPERM,
              "a published UID map cannot be replaced");
    CHECK_ERR(write_text("/proc/self/setgroups", "deny   \n"), EINVAL,
              "setgroups policy writes must fit the Linux input limit");
    CHECK_ERR(write_text("/proc/self/setgroups", " deny\n"), EINVAL,
              "setgroups policy does not permit leading whitespace");
    CHECK_RET(write_text("/proc/self/setgroups", "deny \n"), 0,
              "disable setgroups with permitted trailing whitespace");
    CHECK_ERR(write_text("/proc/self/setgroups", "allow\n"), EPERM,
              "a denied setgroups policy cannot be enabled again");
    CHECK_RET(write_text("/proc/self/gid_map", "2000 0 1\n"), 0,
              "map namespace GID 2000 to initial GID zero");
    check_initial_map("gid", 2000);
    check_ids(1000, 2000);
    CHECK_ERR(syscall(SYS_setuid, 1001), EINVAL, "unmapped UID input is rejected");
    CHECK_ERR(syscall(SYS_setgid, 2001), EINVAL, "unmapped GID input is rejected");
    CHECK_RET(syscall(SYS_setresuid, 1000, 1000, 1000), 0, "resolve mapped UID inputs");
    CHECK_RET(syscall(SYS_setresgid, 2000, 2000, 2000), 0, "resolve mapped GID inputs");
    CHECK_RET(syscall(SYS_setuid, 1000), 0, "resolve a mapped setuid input");
    CHECK_RET(syscall(SYS_setgid, 2000), 0, "resolve a mapped setgid input");
    CHECK_RET(syscall(SYS_setreuid, -1, 1000), 0, "resolve a mapped setreuid input");
    CHECK_RET(syscall(SYS_setregid, -1, 2000), 0, "resolve a mapped setregid input");
    CHECK((unsigned)syscall(SYS_setfsuid, 1000) == 1000, "setfsuid resolves a mapped ID");
    CHECK((unsigned)syscall(SYS_setfsgid, 2000) == 2000, "setfsgid resolves a mapped ID");
    check_ids(1000, 2000);
    int outer_map = open("/proc/self/uid_map", O_RDONLY | O_CLOEXEC);
    CHECK(outer_map >= 0, "open a UID map before changing namespace");
    CHECK_RET(syscall(SYS_unshare, CLONE_NEWUSER), 0, "create a nested user namespace");
    CHECK_RET(write_text("/proc/self/uid_map", "10 1000 1\n"), 0,
              "resolve the child UID map through the parent's map");
    CHECK_RET(write_text("/proc/self/setgroups", "deny\n"), 0, "disable nested setgroups");
    CHECK_RET(write_text("/proc/self/gid_map", "20 2000 1\n"), 0,
              "resolve the child GID map through the parent's map");
    check_ids(10, 20);
    if (outer_map >= 0) {
        check_id_map_fd(outer_map, 1000, 0, 1);
        int copied = dup(outer_map);
        CHECK(copied >= 0 && lseek(copied, 0, SEEK_SET) == 0,
              "duplicate the open map description and rewind its shared offset");
        if (copied >= 0) { check_id_map_fd(copied, 1000, 0, 1); close(copied); }
        close(outer_map);
    }
    int inner_map = open("/proc/self/uid_map", O_RDONLY | O_CLOEXEC);
    CHECK(inner_map >= 0, "open the nested namespace UID map");
    if (inner_map >= 0) { check_id_map_fd(inner_map, 10, 1000, 1); close(inner_map); }
}

int main(void)
{
    TEST_START("user namespace ID maps");
    credential_owner = getpid();
    CHECK_RET(socketpair(AF_UNIX, SOCK_DGRAM, 0, credential_pair), 0, "create credential identity peers");
    int passcred = 1;
    CHECK_RET(setsockopt(credential_pair[1], SOL_SOCKET, SO_PASSCRED, &passcred, sizeof(passcred)),
              0, "enable implicit credential delivery");
    gid_t initial_group = 0;
    CHECK_RET(syscall(SYS_setgroups, 1, &initial_group), 0, "seed an inherited supplementary group");
    fflush(NULL);
    pid_t child = fork();
    CHECK(child >= 0, "fork an isolated mapping observer");
    if (child == 0) {
        __fail = 0;
        run_mapping_case();
        fflush(NULL);
        _exit(__fail ? 1 : 0);
    }
    if (child > 0) {
        int status = 0;
        CHECK_RET(waitpid(child, &status, 0), child, "reap mapping observer");
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, "namespace mapping contract");
    }
    check_ids(0, 0);
    close(credential_pair[0]);
    close(credential_pair[1]);
    TEST_DONE();
}
