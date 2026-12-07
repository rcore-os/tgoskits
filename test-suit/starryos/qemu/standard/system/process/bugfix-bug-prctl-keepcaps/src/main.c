#define _GNU_SOURCE
#include <errno.h>
#include <limits.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#include "exec_capabilities.h"

#ifndef PR_SET_KEEPCAPS
#define PR_SET_KEEPCAPS 8
#endif

#ifndef PR_GET_KEEPCAPS
#define PR_GET_KEEPCAPS 7
#endif

#define LINUX_CAPABILITY_VERSION_3 0x20080522U
#define CAP_CHOWN 0
#define SECBIT_NO_CAP_AMBIENT_RAISE (1UL << 6)

struct capability_header {
    uint32_t version;
    int32_t pid;
};

struct capability_data {
    uint32_t effective;
    uint32_t permitted;
    uint32_t inheritable;
};

static int passed;
static int failed;

static void note_pass(const char *name)
{
    printf("PASS: %s\n", name);
    passed++;
}

static void note_fail(const char *name, const char *detail)
{
    printf("FAIL: %s: %s\n", name, detail);
    failed++;
}

static long prctl_raw(int option, unsigned long arg2)
{
    return syscall(SYS_prctl, option, arg2, 0, 0, 0);
}

static int read_capabilities(struct capability_data data[2])
{
    struct capability_header header = {
        .version = LINUX_CAPABILITY_VERSION_3,
        .pid = 0,
    };
    memset(data, 0, sizeof(*data) * 2);
    return (int)syscall(SYS_capget, &header, data);
}

static uint64_t capability_mask(const struct capability_data data[2],
                                int permitted)
{
    uint32_t low = permitted ? data[0].permitted : data[0].effective;
    uint32_t high = permitted ? data[1].permitted : data[1].effective;
    return (uint64_t)low | ((uint64_t)high << 32);
}

static void expect_value(const char *name, long expected)
{
    errno = 0;
    long ret = prctl_raw(PR_GET_KEEPCAPS, 0);
    if (ret == expected) {
        note_pass(name);
        return;
    }

    char detail[160];
    snprintf(detail, sizeof(detail), "ret=%ld errno=%d (%s), expected %ld",
             ret, errno, strerror(errno), expected);
    note_fail(name, detail);
}

static void expect_set(const char *name, unsigned long value)
{
    errno = 0;
    long ret = prctl_raw(PR_SET_KEEPCAPS, value);
    if (ret == 0) {
        note_pass(name);
        return;
    }

    char detail[160];
    snprintf(detail, sizeof(detail), "ret=%ld errno=%d (%s), expected 0",
             ret, errno, strerror(errno));
    note_fail(name, detail);
}

static void expect_invalid_set(unsigned long value, const char *name)
{
    errno = 0;
    long ret = prctl_raw(PR_SET_KEEPCAPS, value);
    int saved_errno = errno;
    if (ret == -1 && saved_errno == EINVAL) {
        note_pass(name);
        return;
    }

    char detail[192];
    snprintf(detail, sizeof(detail),
             "ret=%ld errno=%d (%s), expected -1/EINVAL for state=%lu",
             ret, saved_errno, strerror(saved_errno), value);
    note_fail(name, detail);
}

static int verify_setuid_transition(void)
{
    if (geteuid() != 0) {
        fprintf(stderr, "setuid capability transition requires euid 0\n");
        return 1;
    }

    struct capability_data before[2];
    struct capability_data after[2];
    if (read_capabilities(before) != 0) {
        perror("capget before setuid");
        return 1;
    }
    uint64_t permitted_before = capability_mask(before, 1);
    if (permitted_before == 0) {
        fprintf(stderr, "root process unexpectedly has no permitted capabilities\n");
        return 1;
    }

    if (prctl_raw(PR_SET_KEEPCAPS, 1) != 0) {
        perror("PR_SET_KEEPCAPS before setuid");
        return 1;
    }
    if (setuid(65534) != 0) {
        perror("setuid(65534)");
        return 1;
    }
    if (read_capabilities(after) != 0) {
        perror("capget after setuid");
        return 1;
    }

    uint64_t permitted_after = capability_mask(after, 1);
    uint64_t effective_after = capability_mask(after, 0);
    if (permitted_after != permitted_before) {
        fprintf(stderr,
                "permitted capabilities changed: before=%#llx after=%#llx\n",
                (unsigned long long)permitted_before,
                (unsigned long long)permitted_after);
        return 1;
    }
    if (effective_after != 0) {
        fprintf(stderr, "effective capabilities not cleared: %#llx\n",
                (unsigned long long)effective_after);
        return 1;
    }
    if (prctl_raw(PR_GET_KEEPCAPS, 0) != 1) {
        fprintf(stderr, "keepcaps flag was not retained across setuid\n");
        return 1;
    }
    return 0;
}

static int verify_exec_reset(const char *self_path)
{
    if (prctl_raw(PR_SET_KEEPCAPS, 1) != 0) {
        perror("PR_SET_KEEPCAPS before exec");
        return 1;
    }
    execl(self_path, self_path, "--verify-exec-reset", NULL);
    perror("execl self");
    return 1;
}

static void expect_child_success(const char *name,
                                 int (*child_fn)(const char *),
                                 const char *argument)
{
    fflush(NULL);
    pid_t pid = fork();
    if (pid < 0) {
        note_fail(name, "fork failed");
        return;
    }
    if (pid == 0) {
        _exit(child_fn(argument) == 0 ? 0 : 1);
    }

    int status;
    if (waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
        WEXITSTATUS(status) == 0) {
        note_pass(name);
        return;
    }

    char detail[96];
    snprintf(detail, sizeof(detail), "child status=%#x", status);
    note_fail(name, detail);
}

static int setuid_child_adapter(const char *unused)
{
    (void)unused;
    return verify_setuid_transition();
}

/* Exercise the other credential writers while retaining CAP_SETUID for the
 * final raw setuid. The controlling thread must retain its entire snapshot. */
static int mutate_raw_thread_credentials(void)
{
    struct capability_header header = {
        .version = LINUX_CAPABILITY_VERSION_3,
        .pid = 0,
    };
    struct capability_data caps[2];
    if (read_capabilities(caps) != 0) {
        return -1;
    }
    caps[0].inheritable |= 1U << CAP_CHOWN;
    if (syscall(SYS_capset, &header, caps) != 0 ||
        syscall(SYS_prctl, PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, CAP_CHOWN, 0, 0) != 0 ||
        prctl_raw(PR_CAPBSET_DROP, CAP_CHOWN) != 0 ||
        prctl_raw(PR_SET_SECUREBITS, SECBIT_NO_CAP_AMBIENT_RAISE) != 0) {
        return -1;
    }
    gid_t groups[] = {1001, 1002};
    if (syscall(SYS_setgroups, 2, groups) != 0 ||
        syscall(SYS_setregid, 1001, 1002) != 0 ||
        syscall(SYS_setresgid, 1003, 1004, 1005) != 0 ||
        syscall(SYS_setgid, 1006) != 0) {
        return -1;
    }
    syscall(SYS_setfsgid, 1007);
    syscall(SYS_setfsuid, 1008);
    if (syscall(SYS_setfsgid, -1) != 1007 ||
        syscall(SYS_setfsuid, -1) != 1008) {
        errno = EINVAL;
        return -1;
    }
    return 0;
}

struct sibling_credential_snapshot {
    gid_t gids[3];
    gid_t groups[64];
    int group_count;
    uid_t fsuid;
    gid_t fsgid;
    struct capability_data caps[2];
    long bounding_chown;
    long ambient_chown;
    long securebits;
};

static int snapshot_sibling_credentials(struct sibling_credential_snapshot *out)
{
    memset(out, 0, sizeof(*out));
    if (getresgid(&out->gids[0], &out->gids[1], &out->gids[2]) != 0 ||
        (out->group_count = getgroups(64, out->groups)) < 0 ||
        read_capabilities(out->caps) != 0) {
        return -1;
    }
    out->fsuid = syscall(SYS_setfsuid, -1);
    out->fsgid = syscall(SYS_setfsgid, -1);
    out->bounding_chown = prctl_raw(PR_CAPBSET_READ, CAP_CHOWN);
    out->ambient_chown = syscall(SYS_prctl, PR_CAP_AMBIENT,
                                 PR_CAP_AMBIENT_IS_SET, CAP_CHOWN, 0, 0);
    out->securebits = prctl_raw(PR_GET_SECUREBITS, 0);
    return out->bounding_chown < 0 || out->ambient_chown < 0 ||
                   out->securebits < 0 ? -1 : 0;
}

static int sibling_credentials_match(const struct sibling_credential_snapshot *a,
                                     const struct sibling_credential_snapshot *b)
{
    return memcmp(a->gids, b->gids, sizeof(a->gids)) == 0 &&
           a->group_count == b->group_count &&
           memcmp(a->groups, b->groups,
                  (size_t)a->group_count * sizeof(gid_t)) == 0 &&
           a->fsuid == b->fsuid && a->fsgid == b->fsgid &&
           memcmp(a->caps, b->caps, sizeof(a->caps)) == 0 &&
           a->bounding_chown == b->bounding_chown &&
           a->ambient_chown == b->ambient_chown &&
           a->securebits == b->securebits;
}

struct sibling_keepcaps_state {
    int use_libc_setuid;
    int raw_mutators_result;
    atomic_int ready;
    atomic_int start;
    long keepcaps;
    int keepcaps_errno;
    long setuid_result;
    int setuid_errno;
    int capget_before_result;
    int capget_before_errno;
    int capget_after_result;
    int capget_after_errno;
    uint64_t permitted_before;
    uint64_t permitted_after;
};

static void *sibling_keepcaps_worker(void *argument)
{
    struct sibling_keepcaps_state *state = argument;
    atomic_store_explicit(&state->ready, 1, memory_order_release);
    while (atomic_load_explicit(&state->start, memory_order_acquire) == 0) {
        sched_yield();
    }

    errno = 0;
    state->keepcaps = prctl_raw(PR_GET_KEEPCAPS, 0);
    state->keepcaps_errno = errno;

    struct capability_data before[2];
    errno = 0;
    state->capget_before_result = read_capabilities(before);
    state->capget_before_errno = errno;
    if (state->capget_before_result == 0) {
        state->permitted_before = capability_mask(before, 1);
    }

    if (!state->use_libc_setuid &&
        (state->raw_mutators_result = mutate_raw_thread_credentials()) != 0) {
        perror("raw sibling credential mutation");
        return NULL;
    }

    errno = 0;
    state->setuid_result = state->use_libc_setuid ? setuid(65534) : syscall(SYS_setuid, 65534);
    state->setuid_errno = errno;

    struct capability_data after[2];
    errno = 0;
    state->capget_after_result = read_capabilities(after);
    state->capget_after_errno = errno;
    if (state->capget_after_result == 0) {
        state->permitted_after = capability_mask(after, 1);
    }
    return NULL;
}

static int verify_sibling_thread_isolation(const char *mode)
{
    int use_libc = strcmp(mode, "libc") == 0;
    if (geteuid() != 0) {
        fprintf(stderr, "thread-local keepcaps test requires euid 0\n");
        return 1;
    }

    struct capability_data controlling_before[2];
    if (read_capabilities(controlling_before) != 0) {
        perror("controlling thread capget before sibling setuid");
        return 1;
    }
    uint64_t controlling_permitted_before =
        capability_mask(controlling_before, 1);
    if (controlling_permitted_before == 0) {
        fprintf(stderr,
                "controlling thread unexpectedly has no permitted capabilities\n");
        return 1;
    }

    uint64_t controlling_effective_before = capability_mask(controlling_before, 0);
    uid_t ids_before[3];
    if (getresuid(&ids_before[0], &ids_before[1], &ids_before[2]) != 0) {
        perror("controlling thread getresuid before mutation");
        return 1;
    }
    struct sibling_keepcaps_state state = {0};
    state.use_libc_setuid = use_libc;
    atomic_init(&state.ready, 0);
    atomic_init(&state.start, 0);

    pthread_t sibling;
    int create_result =
        pthread_create(&sibling, NULL, sibling_keepcaps_worker, &state);
    if (create_result != 0) {
        fprintf(stderr, "pthread_create failed: %s\n", strerror(create_result));
        return 1;
    }
    while (atomic_load_explicit(&state.ready, memory_order_acquire) == 0) {
        sched_yield();
    }

    if (prctl_raw(PR_SET_KEEPCAPS, 1) != 0) {
        perror("PR_SET_KEEPCAPS in controlling thread");
        atomic_store_explicit(&state.start, 1, memory_order_release);
        pthread_join(sibling, NULL);
        return 1;
    }
    struct sibling_credential_snapshot snapshot_before;
    if (snapshot_sibling_credentials(&snapshot_before) != 0) {
        perror("controlling credential snapshot before mutation");
        atomic_store_explicit(&state.start, 1, memory_order_release);
        pthread_join(sibling, NULL);
        return 1;
    }
    atomic_store_explicit(&state.start, 1, memory_order_release);

    int join_result = pthread_join(sibling, NULL);
    if (join_result != 0) {
        fprintf(stderr, "pthread_join failed: %s\n", strerror(join_result));
        return 1;
    }
    if (state.raw_mutators_result != 0) {
        fprintf(stderr, "raw sibling credential operations failed\n");
        return 1;
    }
    if (state.keepcaps != 0) {
        fprintf(stderr,
                "sibling observed keepcaps=%ld errno=%d (%s), expected 0\n",
                state.keepcaps, state.keepcaps_errno,
                strerror(state.keepcaps_errno));
        return 1;
    }
    if (state.capget_before_result != 0 || state.permitted_before == 0) {
        fprintf(stderr,
                "sibling capget before setuid failed: ret=%d errno=%d (%s) "
                "permitted=%#llx\n",
                state.capget_before_result, state.capget_before_errno,
                strerror(state.capget_before_errno),
                (unsigned long long)state.permitted_before);
        return 1;
    }
    if (state.setuid_result != 0) {
        fprintf(stderr, "sibling setuid failed: ret=%ld errno=%d (%s)\n",
                state.setuid_result, state.setuid_errno,
                strerror(state.setuid_errno));
        return 1;
    }
    if (state.capget_after_result != 0 || state.permitted_after != 0) {
        fprintf(stderr,
                "sibling retained permitted capabilities after setuid: "
                "ret=%d errno=%d (%s) permitted=%#llx\n",
                state.capget_after_result, state.capget_after_errno,
                strerror(state.capget_after_errno),
                (unsigned long long)state.permitted_after);
        return 1;
    }

    errno = 0;
    long controlling_keepcaps = prctl_raw(PR_GET_KEEPCAPS, 0);
    if (controlling_keepcaps != 1) {
        fprintf(stderr,
                "sibling setuid changed controlling keepcaps=%ld errno=%d "
                "(%s), expected 1\n",
                controlling_keepcaps, errno, strerror(errno));
        return 1;
    }

    struct capability_data controlling_after[2];
    if (read_capabilities(controlling_after) != 0) {
        perror("controlling thread capget after sibling setuid");
        return 1;
    }
    uint64_t controlling_permitted_after =
        capability_mask(controlling_after, 1);
    uint64_t controlling_effective_after =
        capability_mask(controlling_after, 0);
    if (controlling_permitted_after != controlling_permitted_before) {
        fprintf(stderr,
                "sibling setuid changed controlling permitted capabilities: "
                "before=%#llx after=%#llx\n",
                (unsigned long long)controlling_permitted_before,
                (unsigned long long)controlling_permitted_after);
        return 1;
    }
    uint64_t expected_effective = use_libc ? 0 : controlling_effective_before;
    if (controlling_effective_after != expected_effective) {
        fprintf(stderr,
                "sibling %s setuid changed controlling effective capabilities: "
                "got=%#llx expected=%#llx\n", mode,
                (unsigned long long)controlling_effective_after,
                (unsigned long long)expected_effective);
        return 1;
    }
    uid_t ids_after[3];
    if (getresuid(&ids_after[0], &ids_after[1], &ids_after[2]) != 0) {
        perror("controlling thread getresuid after mutation");
        return 1;
    }
    for (unsigned int i = 0; i < 3; i++) {
        uid_t expected = use_libc ? 65534 : ids_before[i];
        if (ids_after[i] != expected) {
            fprintf(stderr, "%s setuid changed another thread ID[%u]: got=%u expected=%u\n",
                    mode, i, ids_after[i], expected);
            return 1;
        }
    }
    if (!use_libc) {
        struct sibling_credential_snapshot snapshot_after;
        if (snapshot_sibling_credentials(&snapshot_after) != 0 ||
            !sibling_credentials_match(&snapshot_before, &snapshot_after)) {
            fprintf(stderr, "raw credential writers changed sibling groups, filesystem IDs or capability state\n");
            return 1;
        }
    }
    return 0;
}

enum {
    SCOPE_AMBIENT_CAP = 0,
    SCOPE_DROP_CAP = 1,
    SCOPE_SETPCAP = 8,
    SCOPE_NO_SETUID_FIXUP = 1u << 2,
    SCOPE_NO_SETUID_FIXUP_LOCKED = 1u << 3,
    SCOPE_STAGES = 7,
};

struct credential_scope_snapshot {
    struct capability_data capabilities[2];
    long securebits;
    long bounding;
    long ambient;
};

static int snapshot_credential_scope(struct credential_scope_snapshot *snapshot)
{
    if (read_capabilities(snapshot->capabilities) != 0)
        return -1;
    snapshot->securebits = prctl_raw(PR_GET_SECUREBITS, 0);
    snapshot->bounding = prctl_raw(PR_CAPBSET_READ, SCOPE_DROP_CAP);
    snapshot->ambient = syscall(SYS_prctl, PR_CAP_AMBIENT,
                               PR_CAP_AMBIENT_IS_SET, SCOPE_AMBIENT_CAP, 0, 0);
    return snapshot->securebits < 0 || snapshot->bounding < 0 || snapshot->ambient < 0
               ? -1 : 0;
}

static int credential_scopes_equal(const struct credential_scope_snapshot *left,
                                    const struct credential_scope_snapshot *right)
{
    return memcmp(left->capabilities, right->capabilities,
                  sizeof(left->capabilities)) == 0 &&
           left->securebits == right->securebits &&
           left->bounding == right->bounding && left->ambient == right->ambient;
}

struct credential_scope_state {
    atomic_int ready;
    atomic_int proceed;
    struct credential_scope_snapshot worker;
    int operation_result;
    int operation_errno;
};

static void *credential_scope_worker(void *argument)
{
    struct credential_scope_state *state = argument;
    struct capability_header header = {LINUX_CAPABILITY_VERSION_3, 0};
    struct capability_data reduced[2];
    int result = read_capabilities(reduced);
    if (result == 0) {
        reduced[0].effective &= ~(1u << SCOPE_DROP_CAP);
        reduced[0].permitted &= ~(1u << SCOPE_DROP_CAP);
        reduced[0].inheritable &= ~(1u << SCOPE_DROP_CAP);
        result = (int)syscall(SYS_capset, &header, reduced);
    }

    for (int stage = 0; stage < SCOPE_STAGES; ++stage) {
        if (stage == 1) {
            result = (int)prctl_raw(PR_CAPBSET_DROP, SCOPE_DROP_CAP);
        } else if (stage >= 2 && stage <= 5) {
            int operation = stage == 3 ? PR_CAP_AMBIENT_LOWER
                            : stage == 5 ? PR_CAP_AMBIENT_CLEAR_ALL
                                         : PR_CAP_AMBIENT_RAISE;
            result = (int)syscall(SYS_prctl, PR_CAP_AMBIENT, operation,
                                 operation == PR_CAP_AMBIENT_CLEAR_ALL
                                     ? 0 : SCOPE_AMBIENT_CAP,
                                 0, 0);
        } else if (stage == 6) {
            long securebits = prctl_raw(PR_GET_SECUREBITS, 0);
            result = securebits < 0 ? -1
                     : (int)prctl_raw(PR_SET_SECUREBITS,
                                      (unsigned long)securebits ^ SCOPE_NO_SETUID_FIXUP);
        }
        state->operation_result = result;
        state->operation_errno = result == 0 ? 0 : errno;
        if (snapshot_credential_scope(&state->worker) != 0) {
            state->operation_result = -1;
            state->operation_errno = errno;
        }
        atomic_store_explicit(&state->ready, stage + 1, memory_order_release);
        while (atomic_load_explicit(&state->proceed, memory_order_acquire) != stage + 1)
            sched_yield();
    }
    return NULL;
}

static int verify_credential_prctl_isolation(const char *unused)
{
    (void)unused;
    struct capability_header header = {LINUX_CAPABILITY_VERSION_3, 0};
    struct capability_data seed[2];
    if (read_capabilities(seed) != 0) {
        perror("capget for credential isolation");
        return 1;
    }
    const uint32_t required = (1u << SCOPE_AMBIENT_CAP) | (1u << SCOPE_DROP_CAP) |
                              (1u << SCOPE_SETPCAP);
    if ((seed[0].effective & seed[0].permitted & required) != required) {
        fprintf(stderr, "credential isolation requires inherited CHOWN/DAC_OVERRIDE/SETPCAP\n");
        return 1;
    }
    /* Seed I only from inherited P; neither P nor E gains any capability. */
    seed[0].inheritable |= (1u << SCOPE_AMBIENT_CAP) | (1u << SCOPE_DROP_CAP);
    if (syscall(SYS_capset, &header, seed) != 0 ||
        syscall(SYS_prctl, PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0) != 0) {
        perror("prepare inherited credential scope");
        return 1;
    }
    struct credential_scope_snapshot before;
    if (snapshot_credential_scope(&before) != 0 || before.bounding != 1 ||
        (before.securebits & SCOPE_NO_SETUID_FIXUP_LOCKED) != 0) {
        fprintf(stderr, "credential isolation requires an unlocked securebits fixture\n");
        return 1;
    }
    struct credential_scope_snapshot expected = before;
    expected.capabilities[0].effective &= ~(1u << SCOPE_DROP_CAP);
    expected.capabilities[0].permitted &= ~(1u << SCOPE_DROP_CAP);
    expected.capabilities[0].inheritable &= ~(1u << SCOPE_DROP_CAP);
    struct credential_scope_state state = {0};
    atomic_init(&state.ready, 0);
    atomic_init(&state.proceed, 0);
    pthread_t worker;
    int result = pthread_create(&worker, NULL, credential_scope_worker, &state);
    if (result != 0) {
        fprintf(stderr, "credential pthread_create: %s\n", strerror(result));
        return 1;
    }
    static const char *const stages[SCOPE_STAGES] = {
        "raw capset separation", "bounding drop", "ambient raise", "ambient lower",
        "ambient seed before clear", "ambient clear", "securebits update",
    };
    int errors = 0;
    for (int stage = 0; stage < SCOPE_STAGES; ++stage) {
        while (atomic_load_explicit(&state.ready, memory_order_acquire) != stage + 1)
            sched_yield();
        if (stage >= 1)
            expected.bounding = 0;
        expected.ambient = stage == 2 || stage == 4;
        if (stage == 6)
            expected.securebits ^= SCOPE_NO_SETUID_FIXUP;
        struct credential_scope_snapshot observer;
        int observed = snapshot_credential_scope(&observer);
        if (state.operation_result != 0 || observed != 0 ||
            !credential_scopes_equal(&state.worker, &expected) ||
            !credential_scopes_equal(&observer, &before)) {
            fprintf(stderr,
                    "credential isolation failed after %s: operation=%d errno=%d "
                    "observer=%d worker-or-observer-state-mismatch\n",
                    stages[stage], state.operation_result, state.operation_errno, observed);
            ++errors;
        }
        atomic_store_explicit(&state.proceed, stage + 1, memory_order_release);
    }
    result = pthread_join(worker, NULL);
    if (result != 0) {
        fprintf(stderr, "credential pthread_join: %s\n", strerror(result));
        return 1;
    }
    return errors != 0;
}

static int verify_last_root_identity_drop(const char *root_slot)
{
    unsigned int slot = (unsigned int)strtoul(root_slot, NULL, 10);
    if (slot > 2 || prctl_raw(PR_SET_KEEPCAPS, 0) != 0) {
        return 1;
    }
    uid_t ids[3] = {1000, 1000, 1000};
    ids[slot] = 0;
    if (syscall(SYS_setresuid, ids[0], ids[1], ids[2]) != 0) {
        perror("prepare one remaining root identity");
        return 1;
    }
    struct capability_data before[2], after[2];
    if (read_capabilities(before) != 0 || capability_mask(before, 1) == 0) {
        fprintf(stderr, "mixed root identity must retain permitted capabilities before final drop\n");
        return 1;
    }
    if (syscall(SYS_setresuid, 1000, 1000, 1000) != 0 || read_capabilities(after) != 0) {
        perror("drop the final root identity");
        return 1;
    }
    if (capability_mask(after, 1) != 0 || capability_mask(after, 0) != 0) {
        fprintf(stderr, "last root ID slot %u left P=%#llx E=%#llx after all IDs became ordinary\n",
                slot, (unsigned long long)capability_mask(after, 1),
                (unsigned long long)capability_mask(after, 0));
        return 1;
    }
    return 0;
}

int main(int argc, char **argv)
{
    int ordinary_result = ordinary_exec_probe(argc, argv);
    if (ordinary_result >= 0) {
        return ordinary_result;
    }
    if (argc == 2 && strcmp(argv[1], "--verify-exec-reset") == 0) {
        return prctl_raw(PR_GET_KEEPCAPS, 0) == 0 ? 0 : 1;
    }

    printf("=== bug-prctl-keepcaps ===\n");

    expect_value("PR_GET_KEEPCAPS defaults to 0 after exec", 0);
    expect_set("PR_SET_KEEPCAPS enables the flag", 1);
    expect_value("PR_GET_KEEPCAPS observes the enabled flag", 1);
    expect_invalid_set(2, "PR_SET_KEEPCAPS rejects state 2");
    expect_invalid_set(ULONG_MAX,
                       "PR_SET_KEEPCAPS rejects an unsigned high value");
    expect_value("invalid states leave the flag unchanged", 1);
    expect_set("PR_SET_KEEPCAPS clears the flag", 0);
    expect_value("PR_GET_KEEPCAPS observes the cleared flag", 0);

    expect_child_success(
        "keepcaps preserves permitted and clears effective caps across setuid",
        setuid_child_adapter, NULL);
    expect_child_success(
        "raw setuid updates only its calling thread and retains sibling credentials",
        verify_sibling_thread_isolation, "raw");
    expect_child_success(
        "libc setuid synchronizes process identities while preserving per-thread KEEP_CAPS",
        verify_sibling_thread_isolation, "libc");
    expect_child_success("dropping the last real root ID clears permitted capabilities",
                         verify_last_root_identity_drop, "0");
    expect_child_success("dropping the last effective root ID clears permitted capabilities",
                         verify_last_root_identity_drop, "1");
    expect_child_success("dropping the last saved root ID clears permitted capabilities",
                         verify_last_root_identity_drop, "2");
    expect_child_success(
        "capability prctl mutations stay local after raw capset separation",
        verify_credential_prctl_isolation, NULL);
    expect_child_success("exec resets the keepcaps flag", verify_exec_reset,
                         argv[0]);
    expect_child_success("ordinary exec carries only ambient capabilities into P/E",
                         ordinary_exec_cases, argv[0]);

    printf("=== Results: %d passed, %d failed ===\n", passed, failed);
    if (failed == 0) {
        printf("ALL TESTS PASSED\n");
        return 0;
    }
    printf("SOME TESTS FAILED\n");
    return 1;
}
