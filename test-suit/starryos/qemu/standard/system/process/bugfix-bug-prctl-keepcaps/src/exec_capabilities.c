#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CAP_VERSION_3 0x20080522U
#define SERVICE_CAPS ((1ULL << 8) | (1ULL << 10) | (1ULL << 13))
#define KEEP_CAPS_VALUE (1UL << 4)
#define KEEP_CAPS_LOCKED (1UL << 5)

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

static int ordinary_exec_boundaries(const char *self, const char *only_kind,
                                    int assert_rejection);

int ordinary_exec_probe(int argc, char **argv)
{
    if (argc == 2 && strcmp(argv[1], "--ordinary-exec-boundary-check") == 0)
        return ordinary_exec_boundaries(argv[0], NULL, 1);
    if (argc == 3 && strcmp(argv[1], "--ordinary-exec-boundary-observe") == 0)
        return ordinary_exec_boundaries(argv[0], strcmp(argv[2], "all") == 0 ? NULL : argv[2], 0);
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
    if (strncmp(argv[6], "observe-", 8) == 0) {
        printf("BOUNDARY_EXECUTED: kind=%s E=%llx P=%llx A=%llx uid=%u/%u/%u gid=%u/%u/%u secure=%lu\n",
               argv[6] + 8,
               (unsigned long long)caps_mask(caps, 0),
               (unsigned long long)caps_mask(caps, 1),
               (unsigned long long)got_ambient,
               uid, euid, suid, gid, egid, sgid, getauxval(AT_SECURE));
        return 0;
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
        (syscall(SYS_prctl, PR_GET_SECUREBITS, 0, 0, 0, 0) & KEEP_CAPS_LOCKED) == 0 ||
        syscall(SYS_prctl, PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != nnp ||
        syscall(SYS_prctl, PR_GET_DUMPABLE, 0, 0, 0, 0) != 1 ||
        pdeath != SIGUSR1) {
        fprintf(stderr, "ordinary exec identity, auxv or lifecycle mismatch\n");
        return 1;
    }
    return 0;
}

struct boundary_sibling {
    int input;
    atomic_int ready;
};

static void *boundary_waiter(void *argument)
{
    struct boundary_sibling *sibling = argument;
    atomic_store_explicit(&sibling->ready, 1, memory_order_release);
    char byte;
    (void)read(sibling->input, &byte, 1);
    return NULL;
}

static int copy_setid_fixture(const char *self, char *target, size_t size)
{
    snprintf(target, size, "/ordinary-exec-setid-%ld", (long)getpid());
    int input = open(self, O_RDONLY);
    int output = open(target, O_CREAT | O_EXCL | O_WRONLY, 0700);
    if (input < 0 || output < 0)
        return -1;
    char buffer[4096];
    ssize_t count;
    while ((count = read(input, buffer, sizeof(buffer))) > 0) {
        ssize_t done = 0;
        while (done < count) {
            ssize_t wrote = write(output, buffer + done, (size_t)(count - done));
            if (wrote <= 0)
                return -1;
            done += wrote;
        }
    }
    int result = count < 0 ? -1 : fchmod(output, 04755);
    close(input);
    close(output);
    return result;
}

static int ordinary_exec_child(const char *self, int use_execveat,
                               uint64_t ambient, uint64_t effective, int nnp,
                               const char *boundary)
{
    char setid_path[128];
    if (boundary && strcmp(boundary, "setid") == 0) {
        if (copy_setid_fixture(self, setid_path, sizeof(setid_path)) != 0) {
            perror("set-ID boundary fixture");
            return 1;
        }
        self = setid_path;
    }
    uint64_t bounding;
    if (query_mask(0, &bounding) != 0 ||
        syscall(SYS_setgroups, 0, NULL) != 0 ||
        syscall(SYS_setgid, 1000) != 0 ||
        (boundary && strcmp(boundary, "ids") == 0 &&
         syscall(SYS_setresgid, 1000, 1001, 1001) != 0) ||
        syscall(SYS_prctl, PR_SET_KEEPCAPS, 1, 0, 0, 0) != 0 ||
        syscall(SYS_prctl, PR_SET_SECUREBITS,
                KEEP_CAPS_VALUE | KEEP_CAPS_LOCKED, 0, 0, 0) != 0 ||
        syscall(SYS_setuid, 1000) != 0) {
        perror("prepare ordinary exec identity");
        return 1;
    }
    if (boundary && strcmp(boundary, "namespace") == 0 &&
        (syscall(SYS_unshare, CLONE_NEWUSER) != 0 ||
         syscall(SYS_prctl, PR_SET_KEEPCAPS, 1, 0, 0, 0) != 0)) {
        perror("user namespace boundary setup");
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
    char observation[64];
    if (boundary)
        snprintf(observation, sizeof(observation), "observe-%s", boundary);
    char *args[] = {(char *)self, "--ordinary-exec-caps", amb, inh, bnd,
                    no_new_privs, boundary ? observation :
                    (use_execveat ? "execveat" : "execve"), NULL};
    char *env[] = {NULL};
    struct boundary_sibling sibling;
    pthread_t worker;
    int pipe_fds[2];
    if (boundary && strcmp(boundary, "threads") == 0) {
        if (pipe(pipe_fds) != 0)
            return 1;
        sibling.input = pipe_fds[0];
        atomic_init(&sibling.ready, 0);
        if (pthread_create(&worker, NULL, boundary_waiter, &sibling) != 0)
            return 1;
        while (atomic_load_explicit(&sibling.ready, memory_order_acquire) == 0)
            sched_yield();
    }
    struct cap_data before[2], after[2];
    uint64_t ambient_before, bounding_before;
    if (query_mask(1, &ambient_before) != 0 || query_mask(0, &bounding_before) != 0)
        return 1;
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
    int error = errno;
    if (boundary) {
        uint64_t ambient_after, bounding_after;
        int unchanged = caps_read(after) == 0 &&
            memcmp(before, after, sizeof(before)) == 0 &&
            query_mask(1, &ambient_after) == 0 && ambient_after == ambient_before &&
            query_mask(0, &bounding_after) == 0 && bounding_after == bounding_before &&
            syscall(SYS_prctl, PR_GET_KEEPCAPS, 0, 0, 0, 0) == 1;
        fprintf(stderr, "BOUNDARY_REJECTED: kind=%s errno=%d state_unchanged=%d\n",
                boundary, error, unchanged);
        return unchanged ? error : 254;
    }
    errno = error;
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
                                          cases[i].effective, cases[i].nnp, NULL));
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

static int ordinary_exec_boundaries(const char *self, const char *only_kind,
                                    int assert_rejection)
{
    static const char *kinds[] = {"threads", "ids", "namespace", "setid"};
    unsigned int observed = 0, mismatches = 0;
    for (unsigned int i = 0; i < sizeof(kinds) / sizeof(kinds[0]); ++i) {
        if (only_kind && strcmp(only_kind, kinds[i]) != 0)
            continue;
        fflush(NULL);
        pid_t pid = fork();
        if (pid == 0)
            _exit(ordinary_exec_child(self, 0, SERVICE_CAPS, 0, 0, kinds[i]));
        int status = 0;
        int result = pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status)
                         ? WEXITSTATUS(status) : 255;
        char fixture[128];
        snprintf(fixture, sizeof(fixture), "/ordinary-exec-setid-%ld", (long)pid);
        (void)unlink(fixture);
        ++observed;
        printf("BOUNDARY_OBSERVATION: kind=%s child_exit=%d expectation=%s\n",
               kinds[i], result, assert_rejection ? "EOPNOTSUPP" : "observation-only");
        if (assert_rejection && result != EOPNOTSUPP)
            ++mismatches;
    }
    if (observed == 0)
        return 1;
    printf("ORDINARY_EXEC_BOUNDARIES: observed=%u mismatches=%u mode=%s\n",
           observed, mismatches, assert_rejection ? "assert-rejection" : "observation-only");
    fflush(stdout);
    return mismatches != 0;
}

#ifdef ORDINARY_EXEC_STANDALONE
int main(int argc, char **argv)
{
    int result = ordinary_exec_probe(argc, argv);
    return result >= 0 ? result : ordinary_exec_cases(argv[0]);
}
#endif
