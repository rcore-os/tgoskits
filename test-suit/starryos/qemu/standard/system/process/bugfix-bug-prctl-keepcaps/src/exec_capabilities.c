#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CAP_VERSION_3 0x20080522U
#define SERVICE_CAPS ((1ULL << 8) | (1ULL << 10) | (1ULL << 13))
#define KEEP_CAPS_VALUE (1UL << 4)

struct cap_header { uint32_t version; int32_t pid; };
struct cap_data { uint32_t effective, permitted, inheritable; };

static int caps_read(struct cap_data data[2])
{
    struct cap_header header = {CAP_VERSION_3, 0};
    memset(data, 0, sizeof(*data) * 2);
    return syscall(SYS_capget, &header, data);
}

static uint64_t caps_mask(const struct cap_data caps[2], int field)
{
    uint32_t lo = field == 0 ? caps[0].effective :
                  field == 1 ? caps[0].permitted : caps[0].inheritable;
    uint32_t hi = field == 0 ? caps[1].effective :
                  field == 1 ? caps[1].permitted : caps[1].inheritable;
    return lo | ((uint64_t)hi << 32);
}

static int query_mask(int ambient, uint64_t *mask)
{
    *mask = 0;
    for (unsigned int i = 0; i < 64; ++i) {
        errno = 0;
        long ret = ambient ? syscall(SYS_prctl, PR_CAP_AMBIENT,
                                     PR_CAP_AMBIENT_IS_SET, i, 0, 0)
                           : syscall(SYS_prctl, PR_CAPBSET_READ, i, 0, 0, 0);
        if (ret < 0 && errno == EINVAL)
            return 0;
        if (ret < 0)
            return -1;
        if (ret != 0)
            *mask |= 1ULL << i;
    }
    return 0;
}

int ordinary_exec_probe(int argc, char **argv)
{
    if (argc < 2 || strcmp(argv[1], "--ordinary-exec-caps") != 0)
        return -1;
    if (argc != 7)
        return 1;
    uint64_t ambient = strtoull(argv[2], NULL, 16);
    uint64_t inheritable = strtoull(argv[3], NULL, 16);
    uint64_t bounding = strtoull(argv[4], NULL, 16);
    int nnp = atoi(argv[5]);
    (void)argv[6];
    struct cap_data caps[2];
    uint64_t got_ambient, got_bounding;
    uid_t uid, euid, suid;
    gid_t gid, egid, sgid;
    int pdeath = 0;
    if (caps_read(caps) != 0 || query_mask(1, &got_ambient) != 0 ||
        query_mask(0, &got_bounding) != 0 ||
        getresuid(&uid, &euid, &suid) != 0 ||
        getresgid(&gid, &egid, &sgid) != 0 ||
        syscall(SYS_prctl, PR_GET_PDEATHSIG, &pdeath, 0, 0, 0) != 0) {
        perror("ordinary exec output snapshot");
        return 1;
    }
    if (caps_mask(caps, 0) != ambient || caps_mask(caps, 1) != ambient ||
        caps_mask(caps, 2) != inheritable || got_ambient != ambient ||
        got_bounding != bounding) {
        fprintf(stderr, "ordinary exec caps: E=%llx P=%llx I=%llx A=%llx B=%llx expected P/E/A=%llx I=%llx B=%llx\n",
                (unsigned long long)caps_mask(caps, 0),
                (unsigned long long)caps_mask(caps, 1),
                (unsigned long long)caps_mask(caps, 2),
                (unsigned long long)got_ambient,
                (unsigned long long)got_bounding,
                (unsigned long long)ambient,
                (unsigned long long)inheritable,
                (unsigned long long)bounding);
        return 1;
    }
    if (uid != 1000 || euid != 1000 || suid != 1000 ||
        gid != 1000 || egid != 1000 || sgid != 1000 ||
        syscall(SYS_setfsuid, -1) != 1000 ||
        syscall(SYS_setfsgid, -1) != 1000 ||
        getauxval(AT_UID) != 1000 || getauxval(AT_EUID) != 1000 ||
        getauxval(AT_GID) != 1000 || getauxval(AT_EGID) != 1000 ||
        getauxval(AT_SECURE) != 0 ||
        syscall(SYS_prctl, PR_GET_KEEPCAPS, 0, 0, 0, 0) != 0 ||
        (syscall(SYS_prctl, PR_GET_SECUREBITS, 0, 0, 0, 0) & KEEP_CAPS_VALUE) != 0 ||
        syscall(SYS_prctl, PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != nnp ||
        syscall(SYS_prctl, PR_GET_DUMPABLE, 0, 0, 0, 0) != 1 ||
        pdeath != SIGUSR1) {
        fprintf(stderr, "ordinary exec identity, auxv or lifecycle mismatch\n");
        return 1;
    }
    return 0;
}

static int ordinary_exec_child(const char *self, int use_execveat,
                               uint64_t ambient, uint64_t effective, int nnp)
{
    uint64_t bounding;
    if (query_mask(0, &bounding) != 0 ||
        syscall(SYS_setgroups, 0, NULL) != 0 ||
        syscall(SYS_setgid, 1000) != 0 ||
        syscall(SYS_prctl, PR_SET_KEEPCAPS, 1, 0, 0, 0) != 0 ||
        syscall(SYS_setuid, 1000) != 0) {
        perror("prepare ordinary exec identity");
        return 1;
    }
    struct cap_header header = {CAP_VERSION_3, 0};
    struct cap_data caps[2] = {
        {(uint32_t)effective, (uint32_t)(SERVICE_CAPS | 1), (uint32_t)SERVICE_CAPS},
        {0, 0, 0},
    };
    if (syscall(SYS_capset, &header, caps) != 0) {
        perror("prepare ordinary exec capability sets");
        return 1;
    }
    for (unsigned int i = 0; i < 64; ++i)
        if ((ambient & (1ULL << i)) &&
            syscall(SYS_prctl, PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, i, 0, 0) != 0) {
            perror("prepare ambient capability set");
            return 1;
        }
    if ((nnp && syscall(SYS_prctl, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) ||
        syscall(SYS_prctl, PR_SET_DUMPABLE, 1, 0, 0, 0) != 0 ||
        syscall(SYS_prctl, PR_SET_PDEATHSIG, SIGUSR1, 0, 0, 0) != 0)
        return 1;

    char amb[24], inh[24], bnd[24], no_new_privs[8];
    snprintf(amb, sizeof(amb), "%llx", (unsigned long long)ambient);
    snprintf(inh, sizeof(inh), "%llx", (unsigned long long)SERVICE_CAPS);
    snprintf(bnd, sizeof(bnd), "%llx", (unsigned long long)bounding);
    snprintf(no_new_privs, sizeof(no_new_privs), "%d", nnp);
    char *args[] = {(char *)self, "--ordinary-exec-caps", amb, inh, bnd,
                    no_new_privs, use_execveat ? "execveat" : "execve", NULL};
    char *env[] = {NULL};
    struct cap_data before[2], after[2];
    if (caps_read(before) != 0)
        return 1;
    errno = 0;
    long ret = syscall(SYS_execve, "/ordinary-exec-no-such-file", args, env);
    if (ret != -1 || errno != ENOENT || caps_read(after) != 0 ||
        memcmp(before, after, sizeof(before)) != 0 ||
        syscall(SYS_prctl, PR_GET_KEEPCAPS, 0, 0, 0, 0) != 1) {
        fprintf(stderr, "failed exec changed capability state\n");
        return 1;
    }
    if (use_execveat) {
        int fd = open(self, O_PATH | O_CLOEXEC);
        if (fd < 0)
            return 1;
        syscall(SYS_execveat, fd, "", args, env, AT_EMPTY_PATH);
    } else {
        syscall(SYS_execve, self, args, env);
    }
    perror("ordinary exec");
    return 1;
}

int ordinary_exec_cases(const char *self)
{
    static const struct { uint64_t ambient, effective; int nnp; } cases[] = {
        {SERVICE_CAPS, 0, 0},
        {0, 1ULL << 8, 0},
        {SERVICE_CAPS, 0, 1},
        {1ULL << 10, 1ULL << 8, 0},
    };
    unsigned int passed = 0, failed = 0;
    fflush(NULL);
    for (unsigned int entry = 0; entry < 2; ++entry)
        for (unsigned int i = 0; i < sizeof(cases) / sizeof(cases[0]); ++i) {
            pid_t pid = fork();
            if (pid == 0)
                _exit(ordinary_exec_child(self, entry, cases[i].ambient,
                                          cases[i].effective, cases[i].nnp));
            int status = 0;
            if (pid > 0 && waitpid(pid, &status, 0) == pid &&
                WIFEXITED(status) && WEXITSTATUS(status) == 0) {
                ++passed;
                printf("PASS: ordinary exec entry=%u state=%u\n", entry, i);
            } else {
                ++failed;
                printf("FAIL: ordinary exec entry=%u state=%u status=%#x\n", entry, i, status);
            }
        }
    printf("ORDINARY_EXEC_CAPABILITIES: passed=%u failed=%u\n", passed, failed);
    fflush(stdout);
    return failed != 0;
}

#ifdef ORDINARY_EXEC_STANDALONE
int main(int argc, char **argv)
{
    int result = ordinary_exec_probe(argc, argv);
    return result >= 0 ? result : ordinary_exec_cases(argv[0]);
}
#endif
