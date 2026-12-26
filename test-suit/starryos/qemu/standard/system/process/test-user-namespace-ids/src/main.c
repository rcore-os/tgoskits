#define _GNU_SOURCE
#include "test_framework.h"
#include <fcntl.h>
#include <sched.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <sys/prctl.h>
#include <sys/auxv.h>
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

static int write_bytes(const char *path, const void *text, size_t length)
{
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    ssize_t count = write(fd, text, length);
    int error = errno;
    close(fd);
    errno = error;
    return count == (ssize_t)length ? 0 : -1;
}

static int write_text(const char *path, const char *text)
{
    return write_bytes(path, text, strlen(text));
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
    FILE *status = fopen("/proc/self/status", "r");
    CHECK(status != NULL, "open namespace-projected process status");
    if (status) {
        char line[512];
        int uid_match = 0, gid_match = 0, group_match = 0;
        while (fgets(line, sizeof(line), status)) {
            unsigned ids[4];
            if (sscanf(line, "Uid: %u %u %u %u", &ids[0], &ids[1], &ids[2], &ids[3]) == 4)
                uid_match = ids[0] == uid && ids[1] == uid && ids[2] == uid && ids[3] == uid;
            if (sscanf(line, "Gid: %u %u %u %u", &ids[0], &ids[1], &ids[2], &ids[3]) == 4)
                gid_match = ids[0] == gid && ids[1] == gid && ids[2] == gid && ids[3] == gid;
            if (sscanf(line, "Groups: %u", &ids[0]) == 1) group_match = ids[0] == gid;
        }
        CHECK(uid_match && gid_match && group_match, "proc status IDs agree with direct syscall projections");
        fclose(status);
    }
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
    CHECK_ERR(write_text("/proc/self/uid_map", "+1000 0 1\n"), EINVAL,
              "map numbers do not accept a leading plus sign");
    CHECK_ERR(write_text("/proc/self/uid_map", "\xc2\xa0" "1000 0 1\n"), EINVAL,
              "map separators use Linux ASCII whitespace");
    char transaction[2050];
    memset(transaction, ' ', sizeof(transaction));
    memcpy(transaction, "1000 0 1", sizeof("1000 0 1") - 1);
    transaction[2048] = '!';
    int modes[] = {0, O_APPEND};
    for (size_t index = 0; index < sizeof(modes) / sizeof(modes[0]); index++) {
        int transaction_fd = open("/proc/self/uid_map", O_WRONLY | O_CLOEXEC | modes[index]);
        CHECK(transaction_fd >= 0, "open an ID-map write transaction");
        if (transaction_fd >= 0) {
            CHECK_ERR(syscall(SYS_write, transaction_fd, transaction, sizeof(transaction)), EINVAL,
                      "invalid write tail cannot publish a valid buffered prefix");
            close(transaction_fd);
        }
        int empty_fd = open("/proc/self/uid_map", O_RDONLY | O_CLOEXEC);
        CHECK(empty_fd >= 0, "observe the failed transaction result");
        if (empty_fd >= 0) {
            char value;
            CHECK_RET(syscall(SYS_read, empty_fd, &value, 1), 0,
                      "rejected transaction leaves the complete map unpublished");
            close(empty_fd);
        }
    }
    static const char mapping[] = "4294968296\v0\t1\n\0\xff";
    CHECK_RET(write_bytes("/proc/self/uid_map", mapping, sizeof(mapping) - 1), 0,
              "map parsing preserves u32 conversion and stops at the first NUL");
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
    CHECK_ERR(write_text("/proc/self/uid_map", "10 1000 1\n12 1000 1\n"), EINVAL,
              "overlapping outside ranges leave the nested map unpublished");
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

struct capability_header { uint32_t version; int pid; };
struct capability_word { uint32_t effective, permitted, inheritable; };

static void run_open_authority_case(void)
{
    CHECK_RET(syscall(SYS_setresgid, 65534, 65534, 65534), 0, "prepare ordinary group identity");
    CHECK_RET(syscall(SYS_setresuid, 65534, 65534, 65534), 0, "prepare ordinary user identity");
    CHECK_RET(syscall(SYS_prctl, PR_SET_DUMPABLE, 1, 0, 0, 0), 0,
              "restore ordinary proc inode ownership after changing identity");
    CHECK_RET(syscall(SYS_unshare, CLONE_NEWUSER), 0, "ordinary user creates a user namespace");
    struct capability_header header = {.version = 0x20080522};
    struct capability_word words[2] = {0};
    CHECK_RET(syscall(SYS_capget, &header, words), 0, "read namespace-local capabilities");
    const uint32_t admin = 1u << 21;
    CHECK((words[0].effective & admin) && (words[0].permitted & admin),
          "new namespace credentials establish local administration authority");

    words[0].effective &= ~admin;
    CHECK_RET(syscall(SYS_capset, &header, words), 0, "temporarily clear effective local authority");
    int denied_map = open("/proc/self/uid_map", O_WRONLY | O_CLOEXEC);
    CHECK(denied_map >= 0, "opening uid_map alone does not require target authority");
    int readable_policy = open("/proc/self/setgroups", O_RDONLY | O_CLOEXEC);
    CHECK(readable_policy >= 0, "setgroups policy remains readable without administration authority");
    if (readable_policy >= 0) close(readable_policy);
    CHECK_ERR(open("/proc/self/setgroups", O_WRONLY | O_CLOEXEC), EACCES,
              "setgroups write-open checks target authority");
    words[0].effective |= admin;
    CHECK_RET(syscall(SYS_capset, &header, words), 0, "restore effective authority from permitted set");
    static const char mapping[] = "1000 65534 1\n";
    if (denied_map >= 0) {
        CHECK_ERR(write(denied_map, mapping, sizeof(mapping) - 1), EPERM,
                  "uid_map write retains the opener credential snapshot");
        close(denied_map);
    }
    int authorized_map = open("/proc/self/uid_map", O_WRONLY | O_CLOEXEC);
    int authorized_policy = open("/proc/self/setgroups", O_WRONLY | O_CLOEXEC);
    CHECK(authorized_map >= 0 && authorized_policy >= 0, "capture independently authorized opens");
    words[0].effective &= ~admin;
    CHECK_RET(syscall(SYS_capset, &header, words), 0, "drop current authority after successful opens");
    if (authorized_map >= 0) {
        CHECK_RET(write(authorized_map, mapping, sizeof(mapping) - 1), sizeof(mapping) - 1,
                  "own-ID mapping uses authorized opener without an extra current-target check");
        close(authorized_map);
    }
    if (authorized_policy >= 0) {
        CHECK_RET(write(authorized_policy, "deny\n", 5), 5,
                  "policy write preserves authority established by write-open");
        close(authorized_policy);
    }
    CHECK_RET(syscall(SYS_getuid), 1000, "mapping preserves the ordinary kernel identity");
    CHECK_RET(syscall(SYS_chroot, "/"), 0, "normal helper initialization uses local chroot authority");
    words[0].effective &= ~(1u << 18);
    CHECK_RET(syscall(SYS_capset, &header, words), 0, "clear local chroot authority");
    CHECK_ERR(syscall(SYS_chroot, "/"), EPERM, "chroot still checks the actual effective capability");
}

static const char *exec_mode;

static void run_ordinary_exec_case(void)
{
    CHECK_RET(syscall(SYS_setresgid, 65534, 65534, 65534), 0, "prepare executable group identity");
    CHECK_RET(syscall(SYS_setresuid, 65534, 65534, 65534), 0, "prepare executable user identity");
    CHECK_RET(syscall(SYS_prctl, PR_SET_DUMPABLE, 1, 0, 0, 0), 0, "prepare executable proc ownership");
    CHECK_RET(syscall(SYS_unshare, CLONE_NEWUSER), 0, "prepare executable namespace credential");
    int local_root = strcmp(exec_mode, "--exec-nonroot") != 0;
    CHECK_RET(write_text("/proc/self/uid_map", local_root ? "0 65534 1\n" : "1000 65534 1\n"), 0,
              "map the executable identity independently of the initial UID");
    struct capability_header header = {.version = 0x20080522};
    struct capability_word words[2] = {0};
    CHECK_RET(syscall(SYS_capget, &header, words), 0, "capture pre-exec capability state");
    words[0].effective &= ~(1u << 21);
    words[0].permitted &= ~(1u << 21);
    CHECK_RET(syscall(SYS_capset, &header, words), 0, "drop administration before normal exec");
    if (strcmp(exec_mode, "--exec-root-nnp") == 0) {
        CHECK_RET(syscall(SYS_prctl, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0,
                  "preserve no-new-privileges across namespace-root exec");
    }
    char *args[] = {"test-user-namespace-ids", (char *)exec_mode, NULL};
    char *environment[] = {NULL};
    syscall(SYS_execve, "/proc/self/exe", args, environment);
    CHECK(0, "normal executable transition succeeds");
}

static void run_group_exec_case(void)
{
    CHECK_RET(syscall(SYS_setgroups, 0, NULL), 0, "prepare an empty supplementary group list");
    CHECK_RET(syscall(SYS_setfsgid, 1000), 0, "prepare a filesystem group distinct from effective group");
    struct capability_header header = {.version = 0x20080522};
    struct capability_word words[2] = {0};
    CHECK_RET(syscall(SYS_capget, &header, words), 0, "read ordinary group-exec capabilities");
    words[0].inheritable |= 1u;
    CHECK_RET(syscall(SYS_capset, &header, words), 0, "prepare an inheritable capability within the existing set");
    CHECK_RET(syscall(SYS_prctl, PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, 0, 0, 0), 0,
              "prepare ambient state before the group transition");
    char *args[] = {"test-user-namespace-ids", "--exec-secure-group", NULL};
    char *environment[] = {NULL};
    syscall(SYS_execve, "/proc/self/exe", args, environment);
    CHECK(0, "ordinary group-sensitive executable transition succeeds");
}

static int check_exec_state(const char *mode)
{
    TEST_START("namespace normal executable credential");
    if (strcmp(mode, "--exec-secure-group") == 0) {
        CHECK(getauxval(AT_UID) == (unsigned long)syscall(SYS_getuid) &&
              getauxval(AT_GID) == (unsigned long)syscall(SYS_getgid),
              "group-sensitive exec retains its real identity");
        CHECK_RET(getauxval(AT_SECURE), 1, "group membership change marks the ordinary ELF secure");
        CHECK_RET(syscall(SYS_prctl, PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, 0, 0, 0), 0,
                  "ordinary group transition clears ambient state");
        CHECK_RET(syscall(SYS_setfsgid, -1), syscall(SYS_getegid),
                  "exec filesystem group is reset to the effective group");
        TEST_DONE();
    }
    int local_root = strcmp(mode, "--exec-nonroot") != 0;
    CHECK_RET(syscall(SYS_getuid), local_root ? 0 : 1000, "exec preserves namespace identity");
    CHECK(getauxval(AT_UID) == (unsigned long)syscall(SYS_getuid) &&
          getauxval(AT_EUID) == (unsigned long)syscall(SYS_geteuid) &&
          getauxval(AT_GID) == (unsigned long)syscall(SYS_getgid) &&
          getauxval(AT_EGID) == (unsigned long)syscall(SYS_getegid) &&
          getauxval(AT_SECURE) == 0,
          "ELF auxiliary identities use the committed executable credential");
    struct capability_header header = {.version = 0x20080522};
    struct capability_word words[2] = {0};
    CHECK_RET(syscall(SYS_capget, &header, words), 0, "read post-exec capability state");
    const uint32_t admin = 1u << 21;
    int restore_admin = strcmp(mode, "--exec-root") == 0;
    CHECK(!!(words[0].permitted & admin) == restore_admin &&
          !!(words[0].effective & admin) == restore_admin,
          "ordinary exec follows mapped-root, bounding-set and no-new-privileges rules");
    if (!local_root) {
        CHECK(words[0].effective == 0 && words[0].permitted == 0 &&
              words[1].effective == 0 && words[1].permitted == 0,
              "ordinary nonroot exec clears nonambient namespace capabilities");
    }
    TEST_DONE();
}

static void run_isolated(void (*test)(void), const char *description)
{
    fflush(NULL);
    pid_t child = fork();
    CHECK(child >= 0, "fork an isolated namespace observer");
    if (child == 0) {
        __fail = 0;
        test();
        fflush(NULL);
        _exit(__fail ? 1 : 0);
    }
    if (child > 0) {
        int status = 0;
        CHECK_RET(waitpid(child, &status, 0), child, "reap namespace observer");
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, description);
    }
}

static void check_many_extents(void)
{
    int ready[2], configured[2];
    CHECK_RET(pipe(ready), 0, "create namespace-ready notification");
    CHECK_RET(pipe(configured), 0, "create map-publication notification");
    fflush(NULL);
    pid_t child = fork();
    CHECK(child >= 0, "fork a multi-extent mapping observer");
    if (child == 0) {
        __fail = 0;
        close(ready[0]); close(configured[1]);
        CHECK_RET(syscall(SYS_unshare, CLONE_NEWUSER), 0, "create multi-extent target namespace");
        CHECK_RET(write(ready[1], "r", 1), 1, "notify namespace creation");
        char token;
        CHECK_RET(read(configured[0], &token, 1), 1, "wait for complete map publication");
        FILE *map = fopen("/proc/self/uid_map", "r");
        CHECK(map != NULL, "read the published extent order");
        if (map) {
            for (unsigned index = 0; index < 6; index++) {
                unsigned inside, outside, count;
                CHECK(fscanf(map, "%u %u %u", &inside, &outside, &count) == 3 &&
                      inside == 100 + index * 100 && outside == index && count == 1,
                      "maps beyond inline capacity report extents in inside-ID order");
            }
            fclose(map);
        }
        CHECK_RET(syscall(SYS_getuid), 100, "sorted extents preserve stable identity lookup");
        fflush(NULL);
        _exit(__fail ? 1 : 0);
    }
    close(ready[1]); close(configured[0]);
    if (child > 0) {
        char token, path[64];
        CHECK_RET(read(ready[0], &token, 1), 1, "wait for target namespace creation");
        snprintf(path, sizeof(path), "/proc/%d/uid_map", child);
        CHECK_RET(write_text(path, "600 5 1\n100 0 1\n500 4 1\n200 1 1\n400 3 1\n300 2 1\n"), 0,
                  "parent installs a complete authorized multi-extent map");
        CHECK_RET(write(configured[1], "c", 1), 1, "notify complete map publication");
        int status = 0;
        CHECK_RET(waitpid(child, &status, 0), child, "reap multi-extent observer");
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, "multi-extent mapping contract");
    }
    close(ready[0]); close(configured[1]);
}

int main(int argc, char **argv)
{
    if (argc == 2) return check_exec_state(argv[1]);
    TEST_START("user namespace ID maps");
    credential_owner = getpid();
    CHECK_RET(socketpair(AF_UNIX, SOCK_DGRAM, 0, credential_pair), 0, "create credential identity peers");
    int passcred = 1;
    CHECK_RET(setsockopt(credential_pair[1], SOL_SOCKET, SO_PASSCRED, &passcred, sizeof(passcred)),
              0, "enable implicit credential delivery");
    gid_t initial_group = 0;
    CHECK_RET(syscall(SYS_setgroups, 1, &initial_group), 0, "seed an inherited supplementary group");
    run_isolated(run_mapping_case, "namespace mapping contract");
    run_isolated(run_open_authority_case, "per-open namespace authorization contract");
    check_many_extents();
    const char *exec_modes[] = {"--exec-nonroot", "--exec-root", "--exec-root-nnp"};
    for (size_t index = 0; index < sizeof(exec_modes) / sizeof(exec_modes[0]); index++) {
        exec_mode = exec_modes[index];
        run_isolated(run_ordinary_exec_case, exec_mode);
    }
    run_isolated(run_group_exec_case, "ordinary group-sensitive executable contract");
    check_ids(0, 0);
    close(credential_pair[0]);
    close(credential_pair[1]);
    TEST_DONE();
}
