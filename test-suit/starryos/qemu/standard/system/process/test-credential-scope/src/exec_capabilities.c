#define _GNU_SOURCE
#include <errno.h>
#include <dirent.h>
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
#define SETGID_CAP (1ULL << 6)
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
                                    int expect_unsupported_setid);

static int task_count(void)
{
    DIR *directory = opendir("/proc/self/task");
    if (!directory)
        return -1;
    int count = 0;
    struct dirent *entry;
    while ((entry = readdir(directory)) != NULL)
        if (entry->d_name[0] >= '0' && entry->d_name[0] <= '9')
            ++count;
    closedir(directory);
    return count;
}

static int namespace_inode(ino_t *inode)
{
    int fd = open("/proc/self/ns/user", O_RDONLY | O_CLOEXEC);
    struct stat metadata;
    if (fd < 0)
        return -1;
    int result = fstat(fd, &metadata);
    int saved = errno;
    close(fd);
    errno = saved;
    if (result == 0)
        *inode = metadata.st_ino;
    return result;
}

struct exec_snapshot {
    struct cap_data caps[2];
    uint64_t ambient, bounding;
    uid_t uid, euid, suid, fsuid;
    gid_t gid, egid, sgid, fsgid;
    unsigned long aux_uid, aux_euid, aux_gid, aux_egid, secure;
    long keepcaps, securebits, nnp, dumpable;
    int pdeath, tasks;
    ino_t user_namespace;
};

static int snapshot_read(struct exec_snapshot *state)
{
    memset(state, 0, sizeof(*state));
    if (caps_read(state->caps) != 0 || query_mask(1, &state->ambient) != 0 ||
        query_mask(0, &state->bounding) != 0 ||
        syscall(SYS_getresuid, &state->uid, &state->euid, &state->suid) != 0 ||
        syscall(SYS_getresgid, &state->gid, &state->egid, &state->sgid) != 0 ||
        syscall(SYS_prctl, PR_GET_PDEATHSIG, &state->pdeath, 0, 0, 0) != 0 ||
        namespace_inode(&state->user_namespace) != 0)
        return -1;
    state->fsuid = (uid_t)syscall(SYS_setfsuid, -1);
    state->fsgid = (gid_t)syscall(SYS_setfsgid, -1);
    state->aux_uid = getauxval(AT_UID);
    state->aux_euid = getauxval(AT_EUID);
    state->aux_gid = getauxval(AT_GID);
    state->aux_egid = getauxval(AT_EGID);
    state->secure = getauxval(AT_SECURE);
    state->keepcaps = syscall(SYS_prctl, PR_GET_KEEPCAPS, 0, 0, 0, 0);
    state->securebits = syscall(SYS_prctl, PR_GET_SECUREBITS, 0, 0, 0, 0);
    state->nnp = syscall(SYS_prctl, PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0);
    state->dumpable = syscall(SYS_prctl, PR_GET_DUMPABLE, 0, 0, 0, 0);
    state->tasks = task_count();
    return state->keepcaps < 0 || state->securebits < 0 || state->nnp < 0 ||
                   state->dumpable < 0 || state->tasks < 1 ? -1 : 0;
}

static int root_fixture(const char *kind)
{
    return strcmp(kind, "root-sgid-change") == 0 ||
           strcmp(kind, "root-suid") == 0 || strcmp(kind, "root-sgid") == 0 ||
           strcmp(kind, "root-sgid-noexec") == 0;
}

int ordinary_exec_probe(int argc, char **argv)
{
    if ((argc == 2 || argc == 3) &&
        strcmp(argv[1], "--ordinary-exec-boundary-check") == 0)
        return ordinary_exec_boundaries(argv[0], argc == 3 ? argv[2] : NULL, 1);
    if (argc == 3 && strcmp(argv[1], "--ordinary-exec-boundary-observe") == 0)
        return ordinary_exec_boundaries(argv[0], strcmp(argv[2], "all") == 0 ? NULL : argv[2], 0);
    if (argc < 2 || strcmp(argv[1], "--ordinary-exec-caps") != 0)
        return -1;
    if (argc != 9)
        return 1;
    const char *kind = argv[6];
    uint64_t ambient = strtoull(argv[2], NULL, 16);
    uint64_t inheritable = strtoull(argv[3], NULL, 16);
    uint64_t bounding = strtoull(argv[4], NULL, 16);
    int nnp = atoi(argv[5]);
    int entry_fd = atoi(argv[7]);
    ino_t expected_namespace = (ino_t)strtoull(argv[8], NULL, 16);
    int mixed_ids = strcmp(kind, "ids") == 0;
    int namespaced = strcmp(kind, "namespace") == 0;
    int change_group = strcmp(kind, "root-sgid-change") == 0 && !nnp;
    int active_setid = strcmp(kind, "setid") == 0;
    int root = root_fixture(kind);
    struct exec_snapshot state;
    if (snapshot_read(&state) != 0) {
        perror("ordinary exec output snapshot");
        return 1;
    }
    uint64_t expected_ambient = active_setid || change_group ? 0 : ambient;
    uint64_t expected_permitted = root || active_setid
                                     ? bounding | inheritable | expected_ambient
                                     : expected_ambient;
    uid_t uid = namespaced ? 3000 : root ? 0 : 1000;
    uid_t euid = active_setid ? 0 : uid;
    gid_t gid = namespaced ? 4000 : root ? 0 : 1000;
    gid_t egid = mixed_ids || change_group ? 1001 : gid;
    int secure = mixed_ids || active_setid || change_group;
    /* root-suid deliberately regains permitted bits. commit_creds revokes
     * dumpability/pdeath even though that root exec has AT_SECURE == 0. */
    int commit_revoke = active_setid || strcmp(kind, "root-suid") == 0;
    int dumpable = secure || commit_revoke ? 0 : 1;
    int pdeath = secure || commit_revoke ? 0 : SIGUSR1;
    unsigned long locked = namespaced ? 0 : KEEP_CAPS_LOCKED;
    if (caps_mask(state.caps, 0) != expected_permitted ||
        caps_mask(state.caps, 1) != expected_permitted ||
        caps_mask(state.caps, 2) != inheritable ||
        state.ambient != expected_ambient || state.bounding != bounding) {
        fprintf(stderr, "exec caps kind=%s E=%llx P=%llx I=%llx A=%llx B=%llx expected P/E=%llx I=%llx A=%llx B=%llx\n",
                kind, (unsigned long long)caps_mask(state.caps, 0),
                (unsigned long long)caps_mask(state.caps, 1),
                (unsigned long long)caps_mask(state.caps, 2),
                (unsigned long long)state.ambient, (unsigned long long)state.bounding,
                (unsigned long long)expected_permitted, (unsigned long long)inheritable,
                (unsigned long long)expected_ambient, (unsigned long long)bounding);
        return 1;
    }
    if (state.uid != uid || state.euid != euid || state.suid != euid ||
        state.gid != gid || state.egid != egid || state.sgid != egid ||
        state.fsuid != euid || state.fsgid != egid ||
        state.aux_uid != uid || state.aux_euid != euid ||
        state.aux_gid != gid || state.aux_egid != egid ||
        state.secure != (unsigned long)secure || state.keepcaps != 0 ||
        ((unsigned long)state.securebits & KEEP_CAPS_VALUE) != 0 ||
        ((unsigned long)state.securebits & KEEP_CAPS_LOCKED) != locked ||
        state.nnp != nnp || state.dumpable != dumpable || state.pdeath != pdeath ||
        state.user_namespace != expected_namespace || state.tasks != 1 ||
        syscall(SYS_gettid) != getpid()) {
        fprintf(stderr, "exec lifecycle kind=%s uid=%u/%u/%u fs=%u gid=%u/%u/%u fs=%u aux=%lu/%lu/%lu/%lu secure=%lu keep=%ld bits=%lx nnp=%ld dump=%ld death=%d tasks=%d ns=%llx expected uid=%u/%u gid=%u/%u secure=%d dump=%d death=%d ns=%llx\n",
                kind, state.uid, state.euid, state.suid, state.fsuid,
                state.gid, state.egid, state.sgid, state.fsgid,
                state.aux_uid, state.aux_euid, state.aux_gid, state.aux_egid,
                state.secure, state.keepcaps, (unsigned long)state.securebits,
                state.nnp, state.dumpable, state.pdeath, state.tasks,
                (unsigned long long)state.user_namespace, uid, euid, gid, egid,
                secure, dumpable, pdeath, (unsigned long long)expected_namespace);
        return 1;
    }
    if (entry_fd >= 0) {
        errno = 0;
        if (fcntl(entry_fd, F_GETFD) != -1 || errno != EBADF) {
            fprintf(stderr, "successful exec retained its CLOEXEC entry fd\n");
            return 1;
        }
    }
    printf("EXEC_STATE_VERIFIED: kind=%s tasks=%d secure=%lu dump=%ld death=%d\n",
           kind, state.tasks, state.secure, state.dumpable, state.pdeath);
    return 0;
}

struct boundary_sibling { int input; atomic_int ready; };
static void *boundary_waiter(void *argument)
{
    struct boundary_sibling *sibling = argument;
    atomic_store_explicit(&sibling->ready, 1, memory_order_release);
    char byte;
    (void)read(sibling->input, &byte, 1);
    return NULL;
}

static int copy_setid_fixture(const char *self, char *target, size_t size,
                              uid_t uid, gid_t gid, mode_t mode)
{
    snprintf(target, size, "/ordinary-exec-setid-%ld", (long)getpid());
    int input = open(self, O_RDONLY), output = -1, result = -1;
    if (input < 0)
        return -1;
    output = open(target, O_CREAT | O_EXCL | O_WRONLY, 0700);
    if (output < 0)
        goto done;
    char buffer[4096];
    ssize_t count;
    while ((count = read(input, buffer, sizeof(buffer))) > 0) {
        ssize_t offset = 0;
        while (offset < count) {
            ssize_t wrote = write(output, buffer + offset, (size_t)(count - offset));
            if (wrote <= 0)
                goto done;
            offset += wrote;
        }
    }
    if (count == 0 && fchown(output, uid, gid) == 0 && fchmod(output, mode) == 0)
        result = 0;
done:
    {
        int saved = errno;
        close(input);
        if (output >= 0)
            close(output);
        errno = saved;
    }
    return result;
}

static int write_map(const char *name, const char *value)
{
    int fd = open(name, O_WRONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    ssize_t count = write(fd, value, strlen(value));
    int saved = errno;
    close(fd);
    errno = saved;
    return count == (ssize_t)strlen(value) ? 0 : -1;
}

static int ordinary_exec_child(const char *self, int use_execveat,
                               uint64_t ambient, uint64_t effective, int nnp,
                               const char *scenario)
{
    const char *kind = scenario ? scenario : use_execveat ? "execveat" : "execve";
    int root = root_fixture(kind);
    char fixture[128];
    int denied_group = strcmp(kind, "sgid-unsupported") == 0;
    if (root || denied_group || strcmp(kind, "setid") == 0) {
        int change_group = denied_group || strcmp(kind, "root-sgid-change") == 0;
        mode_t mode = strcmp(kind, "root-sgid-noexec") == 0 ? 02744
                    : change_group || strcmp(kind, "root-sgid") == 0 ? 02755 : 04755;
        gid_t group = change_group || strcmp(kind, "root-sgid-noexec") == 0 ? 1001 : 0;
        if (copy_setid_fixture(self, fixture, sizeof(fixture), 0, group, mode) != 0) {
            perror("set-ID fixture");
            return 1;
        }
        self = fixture;
    }
    if (syscall(SYS_setgroups, 0, NULL) != 0 ||
        (!root && syscall(SYS_setgid, 1000) != 0) ||
        (strcmp(kind, "ids") == 0 && syscall(SYS_setresgid, 1000, 1001, 1001) != 0) ||
        syscall(SYS_prctl, PR_SET_KEEPCAPS, 1, 0, 0, 0) != 0 ||
        syscall(SYS_prctl, PR_SET_SECUREBITS, KEEP_CAPS_VALUE | KEEP_CAPS_LOCKED, 0, 0, 0) != 0 ||
        (!root && syscall(SYS_setuid, 1000) != 0)) {
        perror("prepare ordinary exec identity");
        return 1;
    }
    if (strcmp(kind, "namespace") == 0) {
        if (syscall(SYS_unshare, CLONE_NEWUSER) != 0 ||
            syscall(SYS_prctl, PR_SET_DUMPABLE, 1, 0, 0, 0) != 0 ||
            write_map("/proc/self/uid_map", "3000 1000 1\n") != 0 ||
            write_map("/proc/self/setgroups", "deny\n") != 0 ||
            write_map("/proc/self/gid_map", "4000 1000 1\n") != 0 ||
            syscall(SYS_prctl, PR_SET_KEEPCAPS, 1, 0, 0, 0) != 0) {
            perror("user namespace ordinary exec setup");
            return 1;
        }
    }
    uint64_t bounding;
    if (query_mask(0, &bounding) != 0)
        return 1;
    uint64_t permitted = root && strcmp(kind, "root-suid") != 0
                             ? bounding : SERVICE_CAPS | 1;
    struct cap_header header = {CAP_VERSION_3, 0};
    struct cap_data caps[2] = {
        {(uint32_t)effective, (uint32_t)permitted, (uint32_t)SERVICE_CAPS},
        {(uint32_t)(effective >> 32), (uint32_t)(permitted >> 32), 0},
    };
    if (syscall(SYS_capset, &header, caps) != 0) {
        perror("prepare ordinary exec capability sets");
        return 1;
    }
    for (unsigned i = 0; i < 64; ++i)
        if ((ambient & (1ULL << i)) &&
            syscall(SYS_prctl, PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, i, 0, 0) != 0)
            return 1;
    /* The ordinary nonsecure case starts nondumpable: ENOENT must retain 0,
     * then successful exec restores 1 without clearing the parent signal. */
    int initial_dumpable = strcmp(kind, "execve") == 0 || strcmp(kind, "execveat") == 0 ? 0 : 1;
    if ((nnp && syscall(SYS_prctl, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) ||
        syscall(SYS_prctl, PR_SET_DUMPABLE, initial_dumpable, 0, 0, 0) != 0 ||
        syscall(SYS_prctl, PR_SET_PDEATHSIG, SIGUSR1, 0, 0, 0) != 0)
        return 1;
    struct boundary_sibling sibling;
    pthread_t worker;
    int pipe_fds[2];
    if (strcmp(kind, "threads") == 0) {
        if (pipe2(pipe_fds, O_CLOEXEC) != 0)
            return 1;
        sibling.input = pipe_fds[0];
        atomic_init(&sibling.ready, 0);
        if (pthread_create(&worker, NULL, boundary_waiter, &sibling) != 0)
            return 1;
        while (atomic_load_explicit(&sibling.ready, memory_order_acquire) == 0)
            sched_yield();
    }
    struct exec_snapshot before, after;
    if (snapshot_read(&before) != 0 ||
        before.tasks != (strcmp(kind, "threads") == 0 ? 2 : 1)) {
        perror("pre-exec snapshot/task barrier");
        return 1;
    }
    char amb[24], inh[24], bnd[24], no_new_privs[8], descriptor[24], ns[24];
    snprintf(amb, sizeof(amb), "%llx", (unsigned long long)ambient);
    snprintf(inh, sizeof(inh), "%llx", (unsigned long long)SERVICE_CAPS);
    snprintf(bnd, sizeof(bnd), "%llx", (unsigned long long)bounding);
    snprintf(no_new_privs, sizeof(no_new_privs), "%d", nnp);
    snprintf(descriptor, sizeof(descriptor), "-1");
    snprintf(ns, sizeof(ns), "%llx", (unsigned long long)before.user_namespace);
    char *args[] = {(char *)self, "--ordinary-exec-caps", amb, inh, bnd,
                    no_new_privs, (char *)kind, descriptor, ns, NULL};
    char *env[] = {NULL};
    errno = 0;
    long ret = syscall(SYS_execve, "/ordinary-exec-no-such-file", args, env);
    if (ret != -1 || errno != ENOENT || snapshot_read(&after) != 0 ||
        memcmp(&before, &after, sizeof(before)) != 0) {
        fprintf(stderr, "failed exec changed snapshot kind=%s\n", kind);
        return 1;
    }
    int fd = -1;
    if (use_execveat) {
        fd = open(self, O_PATH | O_CLOEXEC);
        if (fd < 0)
            return 1;
        snprintf(descriptor, sizeof(descriptor), "%d", fd);
        ret = syscall(SYS_execveat, fd, "", args, env, AT_EMPTY_PATH);
    } else {
        ret = syscall(SYS_execve, self, args, env);
    }
    int error = errno;
    int unchanged = snapshot_read(&after) == 0 &&
        memcmp(&before, &after, sizeof(before)) == 0 &&
        (fd < 0 || fcntl(fd, F_GETFD) >= 0);
    if (fd >= 0)
        close(fd);
    fprintf(stderr, "EXEC_REJECTED: kind=%s entry=%s ret=%ld errno=%d unchanged=%d\n",
            kind, use_execveat ? "execveat" : "execve", ret, error, unchanged);
    return unchanged && (denied_group || strcmp(kind, "setid") == 0) ? error : 254;
}

static int run_child(const char *self, int entry, uint64_t ambient,
                     uint64_t effective, int nnp, const char *kind, pid_t *child)
{
    fflush(NULL);
    pid_t pid = fork();
    if (child)
        *child = pid;
    if (pid == 0)
        _exit(ordinary_exec_child(self, entry, ambient, effective, nnp, kind));
    int status = 0;
    pid_t waited;
    do { waited = pid > 0 ? waitpid(pid, &status, 0) : -1; }
    while (waited < 0 && errno == EINTR);
    char fixture[128];
    snprintf(fixture, sizeof(fixture), "/ordinary-exec-setid-%ld", (long)pid);
    (void)unlink(fixture);
    return waited == pid && pid > 0 && WIFEXITED(status) ? WEXITSTATUS(status) : 255;
}

int ordinary_exec_cases(const char *self)
{
    static const struct { uint64_t ambient, effective; int nnp; } cases[] = {
        {SERVICE_CAPS, 0, 0}, {0, 1ULL << 8, 0},
        {SERVICE_CAPS, 0, 1}, {1ULL << 10, 1ULL << 8, 0},
    };
    static const char *fixtures[] = {"root-suid", "root-sgid", "root-sgid-noexec"};
    unsigned passed = 0, failed = 0;
    for (unsigned entry = 0; entry < 2; ++entry) {
        for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); ++i) {
            int result = run_child(self, entry, cases[i].ambient, cases[i].effective,
                                   cases[i].nnp, NULL, NULL);
            if (result == 0) ++passed; else ++failed;
            printf("%s: ordinary exec entry=%u state=%u child_exit=%d\n",
                   result == 0 ? "PASS" : "FAIL", entry, i, result);
        }
        int rejection = run_child(self, entry, SERVICE_CAPS, 0, 0, "sgid-unsupported", NULL);
        if (rejection == EOPNOTSUPP) ++passed; else ++failed;
        printf("%s: unsupported group transition entry=%u child_exit=%d\n",
               rejection == EOPNOTSUPP ? "PASS" : "FAIL", entry, rejection);
        for (int nnp = 0; nnp <= 1; ++nnp) {
            int result = run_child(self, entry, SERVICE_CAPS, SETGID_CAP, nnp,
                                   "root-sgid-change", NULL);
            if (result == 0) ++passed; else ++failed;
            printf("%s: group transition entry=%u nnp=%d child_exit=%d\n",
                   result == 0 ? "PASS" : "FAIL", entry, nnp, result);
        }
        for (unsigned i = 0; i < sizeof(fixtures) / sizeof(fixtures[0]); ++i) {
            int result = run_child(self, entry, SERVICE_CAPS, 0, 0, fixtures[i], NULL);
            if (result == 0) ++passed; else ++failed;
            printf("%s: ordinary exec entry=%u fixture=%s child_exit=%d\n",
                   result == 0 ? "PASS" : "FAIL", entry, fixtures[i], result);
        }
    }
    printf("ORDINARY_EXEC_CAPABILITIES: passed=%u failed=%u\n", passed, failed);
    fflush(stdout);
    return failed != 0;
}

static int ordinary_exec_boundaries(const char *self, const char *only_kind,
                                    int expect_unsupported_setid)
{
    static const char *kinds[] = {"threads", "ids", "namespace", "setid"};
    unsigned observed = 0, mismatches = 0;
    for (unsigned entry = 0; entry < 2; ++entry)
        for (unsigned i = 0; i < sizeof(kinds) / sizeof(kinds[0]); ++i) {
            if (only_kind && strcmp(only_kind, kinds[i]) != 0 &&
                !(strcmp(only_kind, "supported") == 0 && strcmp(kinds[i], "setid") != 0))
                continue;
            int expected = expect_unsupported_setid && strcmp(kinds[i], "setid") == 0
                               ? EOPNOTSUPP : 0;
            int result = run_child(self, entry, SERVICE_CAPS, 0, 0, kinds[i], NULL);
            ++observed;
            if (result != expected)
                ++mismatches;
            printf("BOUNDARY_OBSERVATION: kind=%s entry=%u child_exit=%d expected=%d\n",
                   kinds[i], entry, result, expected);
        }
    printf("ORDINARY_EXEC_BOUNDARIES: observed=%u mismatches=%u mode=%s\n",
           observed, mismatches, expect_unsupported_setid ? "declared-support" : "linux-execution");
    fflush(stdout);
    return observed == 0 || mismatches != 0;
}

#ifdef ORDINARY_EXEC_STANDALONE
int main(int argc, char **argv)
{
    int result = ordinary_exec_probe(argc, argv);
    return result >= 0 ? result : ordinary_exec_cases(argv[0]);
}
#endif
