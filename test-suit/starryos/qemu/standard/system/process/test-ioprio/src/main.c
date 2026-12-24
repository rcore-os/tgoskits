#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

enum { WHO_THREAD = 1, WHO_GROUP = 2, WHO_USER = 3 };
enum { CLASS_NONE = 0, CLASS_RT = 1, CLASS_BE = 2, CLASS_IDLE = 3 };
#define IO_VALUE(c, n) (((c) << 13) | (n))
#define STACK_SIZE (128 * 1024)
/* Linux capability v3 wire ABI; the guest musl sysroot has no Linux headers. */
#define CAP_SYS_ADMIN 21
#define CAP_SYS_NICE 23
struct cap_header { uint32_t version; int pid; };
struct cap_data { uint32_t effective; uint32_t permitted; uint32_t inheritable; };

static long io_get(int which, int who)
{
    return syscall(SYS_ioprio_get, which, who);
}

static long io_set(int which, int who, int priority)
{
    return syscall(SYS_ioprio_set, which, who, priority);
}

static int transfer(int fd, void *buffer, size_t length, int writing)
{
    size_t offset = 0;
    while (offset < length) {
        ssize_t count = writing ? write(fd, (char *)buffer + offset, length - offset)
                                : read(fd, (char *)buffer + offset, length - offset);
        if (count < 0 && errno == EINTR)
            continue;
        if (count <= 0)
            return -1;
        offset += (size_t)count;
    }
    return 0;
}

struct command { char operation; int value; };
struct observation { int tid; long priority; int error; };
struct worker_input { int command_fd; int reply_fd; int ruid; int euid; };
struct worker { pid_t pid; int command_fd; int reply_fd; void *stack; };

static int worker_loop(void *opaque)
{
    struct worker_input input = *(struct worker_input *)opaque;
    if (input.ruid >= 0 &&
        syscall(SYS_setresuid, input.ruid, input.euid, input.euid) != 0)
        return 2;
    struct observation result = { .tid = (int)syscall(SYS_gettid),
                                  .priority = io_get(WHO_THREAD, 0) };
    if (transfer(input.reply_fd, &result, sizeof(result), 1))
        return 3;
    struct command command;
    while (!transfer(input.command_fd, &command, sizeof(command), 0)) {
        if (command.operation == 'Q')
            return 0;
        if (command.operation == 'X') {
            execl("/proc/self/exe", "test-ioprio", "--exec-shared-set", NULL);
            return 127;
        }
        errno = 0;
        if (command.operation == 'S')
            result.priority = io_set(WHO_THREAD, 0, command.value);
        else if (command.operation == 'N')
            result.priority = syscall(SYS_setpriority, PRIO_PROCESS, 0, command.value);
        else if (command.operation == 'P')
            result.priority = io_get(WHO_GROUP, 0);
        else if (command.operation == 'U')
            result.priority = io_get(WHO_USER, 0);
        else if (command.operation == 'A')
            result.priority = io_set(WHO_GROUP, 0, command.value);
        else
            result.priority = io_get(WHO_THREAD, 0);
        result.error = errno;
        if (transfer(input.reply_fd, &result, sizeof(result), 1))
            return 4;
    }
    return 5;
}

static struct worker start_worker(int flags, int ruid, int euid,
                                  struct observation *initial)
{
    struct worker worker = { .pid = -1, .command_fd = -1, .reply_fd = -1 };
    *initial = (struct observation){ .tid = -1, .priority = -2, .error = EIO };
    int commands[2], replies[2];
    int prepared = pipe(commands);
    CHECK(prepared == 0, "create worker command pipe");
    if (prepared)
        return worker;
    prepared = pipe(replies);
    CHECK(prepared == 0, "create worker reply pipe");
    if (prepared) {
        close(commands[0]); close(commands[1]);
        return worker;
    }
    worker.stack = mmap(NULL, STACK_SIZE, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(worker.stack != MAP_FAILED, "allocate worker clone stack");
    if (worker.stack == MAP_FAILED) {
        close(commands[0]); close(commands[1]);
        close(replies[0]); close(replies[1]);
        return worker;
    }
    struct worker_input input = { commands[0], replies[1], ruid, euid };
    worker.pid = clone(worker_loop, (char *)worker.stack + STACK_SIZE,
                       flags | SIGCHLD, &input);
    CHECK(worker.pid >= 0, "clone the prepared worker");
    close(commands[0]); close(replies[1]);
    if (worker.pid < 0) {
        close(commands[1]); close(replies[0]);
        munmap(worker.stack, STACK_SIZE);
        return worker;
    }
    worker.command_fd = commands[1];
    worker.reply_fd = replies[0];
    prepared = transfer(worker.reply_fd, initial, sizeof(*initial), 0);
    CHECK(prepared == 0,
          "worker publishes its actual TID and inherited priority");
    if (prepared) {
        close(worker.command_fd); close(worker.reply_fd);
        kill(worker.pid, SIGKILL);
        int status;
        while (waitpid(worker.pid, &status, 0) < 0 && errno == EINTR) {}
        munmap(worker.stack, STACK_SIZE);
        worker.pid = -1;
    }
    return worker;
}

static struct observation worker_command(struct worker *worker, char operation, int value)
{
    struct command command = { operation, value };
    struct observation result = { .priority = -2, .error = EIO };
    CHECK(transfer(worker->command_fd, &command, sizeof(command), 1) == 0 &&
          transfer(worker->reply_fd, &result, sizeof(result), 0) == 0,
          "worker command completes through its reply event");
    return result;
}

static void finish_worker(struct worker *worker)
{
    if (worker->pid < 0)
        return;
    struct command quit = { 'Q', 0 };
    CHECK(transfer(worker->command_fd, &quit, sizeof(quit), 1) == 0,
          "release pipe-held worker");
    close(worker->command_fd); close(worker->reply_fd);
    int status;
    CHECK(waitpid(worker->pid, &status, 0) == worker->pid &&
          WIFEXITED(status) && WEXITSTATUS(status) == 0, "worker exits and is reaped");
    munmap(worker->stack, STACK_SIZE);
    worker->pid = -1;
}

static void check_encoding(void)
{
    CHECK_RET(io_get(WHO_THREAD, 0), 0, "fresh thread exposes raw unset priority");
    const int accepted[] = {
        IO_VALUE(CLASS_BE, 0), IO_VALUE(CLASS_BE, 7), IO_VALUE(CLASS_BE, 0x3ff << 3),
        IO_VALUE(CLASS_IDLE, 7), IO_VALUE(CLASS_IDLE, 0x1fff),
        IO_VALUE(CLASS_NONE, 8), IO_VALUE(CLASS_RT, 3),
        0x10000 | IO_VALUE(CLASS_BE, 2), -65536, 0,
    };
    for (size_t i = 0; i < sizeof(accepted) / sizeof(accepted[0]); i++) {
        CHECK_RET(io_set(WHO_THREAD, 0, accepted[i]), 0, "accept Linux priority class/level/hint encoding");
        CHECK_RET(io_get(WHO_THREAD, 0), (uint16_t)accepted[i], "raw query preserves accepted low sixteen bits");
    }
    CHECK_ERR(io_set(WHO_THREAD, 0, 1), EINVAL, "NONE with a nonzero level is invalid");
    CHECK_ERR(io_set(0, INT_MAX, IO_VALUE(4, 0)), EINVAL, "priority validation precedes selector lookup");
    CHECK_ERR(io_set(0, 0, IO_VALUE(CLASS_BE, 1)), EINVAL, "invalid set selector is rejected");
    CHECK_ERR(io_get(0, 0), EINVAL, "invalid get selector is rejected");
    CHECK_ERR(io_get(WHO_THREAD, -1), ESRCH, "negative TID has no matching task");
    CHECK_ERR(io_set(WHO_THREAD, -1, IO_VALUE(CLASS_BE, 1)), ESRCH, "negative set TID is absent");
    CHECK_ERR(io_get(WHO_USER, -1), ESRCH, "invalid UID has no matching tasks");
    CHECK_ERR(io_set(WHO_USER, -1, 0), ESRCH, "invalid set UID has no matching tasks");
    CHECK_RET(io_set(WHO_THREAD, 0, 0), 0, "restore default before inheritance cases");
}

static void check_context_inheritance(void)
{
    struct observation initial;
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 3)), 0, "establish parent I/O context");
    struct worker separate = start_worker(0, -1, -1, &initial);
    CHECK(separate.pid > 0, "create ordinary clone worker");
    if (separate.pid > 0) {
        CHECK(initial.priority == IO_VALUE(CLASS_BE, 3), "ordinary clone inherits explicit priority");
        CHECK_RET(io_set(WHO_THREAD, initial.tid, IO_VALUE(CLASS_BE, 1)), 0, "select one worker by actual TID");
        CHECK(worker_command(&separate, 'G', 0).priority == IO_VALUE(CLASS_BE, 1), "selected worker observes its changed priority");
        CHECK_RET(io_get(WHO_THREAD, 0), IO_VALUE(CLASS_BE, 3), "ordinary clone does not share later priority writes");
        finish_worker(&separate);
    }
    struct worker shared = start_worker(CLONE_IO, -1, -1, &initial);
    CHECK(shared.pid > 0, "create CLONE_IO worker with established context");
    if (shared.pid > 0) {
        CHECK(worker_command(&shared, 'S', IO_VALUE(CLASS_IDLE, 2)).priority == 0, "shared worker sets priority");
        CHECK_RET(io_get(WHO_THREAD, 0), IO_VALUE(CLASS_IDLE, 2), "CLONE_IO changes are visible to the parent");
        CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 6)), 0, "parent changes shared priority");
        CHECK(worker_command(&shared, 'G', 0).priority == IO_VALUE(CLASS_BE, 6), "CLONE_IO observes parent writes");
        finish_worker(&shared);
        CHECK_RET(io_get(WHO_THREAD, 0), IO_VALUE(CLASS_BE, 6), "exiting one shared owner preserves the remaining context");
    }
    CHECK_RET(io_set(WHO_THREAD, 0, 0), 0, "retain an established context with raw NONE");
    shared = start_worker(CLONE_IO, -1, -1, &initial);
    if (shared.pid > 0) {
        CHECK(worker_command(&shared, 'S', IO_VALUE(CLASS_BE, 2)).priority == 0, "CLONE_IO shares an established raw NONE context");
        CHECK_RET(io_get(WHO_THREAD, 0), IO_VALUE(CLASS_BE, 2), "raw NONE did not discard context sharing");
        finish_worker(&shared);
    }
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_NONE, 8)), 0, "set NONE with a hint before ordinary clone");
    separate = start_worker(0, -1, -1, &initial);
    if (separate.pid > 0) {
        CHECK(initial.priority == 0, "ordinary clone drops an unset class instead of copying its hint");
        finish_worker(&separate);
    }
}

static int no_context_child(void)
{
    __pass = __fail = 0;
    struct observation initial;
    /* Normal fork from raw NONE drops the parent's context. Pipes and clone
     * do not issue block I/O before this first priority write. */
    struct worker shared = start_worker(CLONE_IO, -1, -1, &initial);
    CHECK(shared.pid > 0 && initial.priority == 0, "clone without a parent context starts unset");
    if (shared.pid > 0) {
        CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 1)), 0, "first parent set creates its own context");
        CHECK(worker_command(&shared, 'G', 0).priority == 0, "CLONE_IO does not invent sharing when no context existed");
        finish_worker(&shared);
    }
    return __fail ? 1 : 0;
}

static void fork_check(int (*operation)(void), const char *message)
{
    fflush(NULL);
    pid_t child = fork();
    CHECK(child >= 0, "fork isolated priority fixture");
    if (!child) {
        int result = operation();
        fflush(NULL);
        _exit(result);
    }
    if (child > 0) {
        int status;
        CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
              WEXITSTATUS(status) == 0, message);
    }
}

static int inherited_group_namespace_child(void)
{
    CHECK_RET(setpgid(0, 0), 0, "create a group before entering a descendant PID namespace");
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 1)), 0,
              "prepare the ancestor member's higher group priority");
    struct observation initial;
    struct worker child = start_worker(CLONE_NEWPID, 1009, 1009, &initial);
    if (child.pid > 0) {
        CHECK_RET(syscall(SYS_setresuid, 1009, 1009, 1009), 0,
                  "drop the ancestor to the child's ordinary UID after privileged PID namespace creation");
        CHECK(initial.tid == 1, "new PID namespace worker publishes namespace-local TID one");
        CHECK(worker_command(&child, 'S', IO_VALUE(CLASS_BE, 7)).priority == 0,
              "set the descendant member's independent lower priority");
        CHECK(worker_command(&child, 'P', 0).priority == IO_VALUE(CLASS_BE, 1),
              "inherited PGRP query includes the PID-invisible ancestor member");
        CHECK(worker_command(&child, 'U', 0).priority == IO_VALUE(CLASS_BE, 7),
              "USER query still excludes the PID-invisible ancestor member");
        CHECK(worker_command(&child, 'A', IO_VALUE(CLASS_BE, 2)).priority == 0,
              "inherited PGRP update succeeds across the PID visibility boundary");
        CHECK_RET(io_get(WHO_THREAD, 0), IO_VALUE(CLASS_BE, 2),
                  "descendant PGRP update actually changes its ancestor member");
        finish_worker(&child);
    }
    return __fail ? 1 : 0;
}

static void *thread_worker(void *opaque)
{
    return (void *)(intptr_t)worker_loop(opaque);
}

static void check_threads_and_groups(void)
{
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 5)), 0, "set thread-group leader priority");
    int commands[2], replies[2];
    int piped = pipe(commands);
    CHECK(piped == 0, "prepare sibling command channel");
    if (piped)
        return;
    piped = pipe(replies);
    CHECK(piped == 0, "prepare sibling reply channel");
    if (piped) {
        close(commands[0]); close(commands[1]);
        return;
    }
    struct worker_input input = { commands[0], replies[1], -1, -1 };
    pthread_t sibling;
    int created = pthread_create(&sibling, NULL, thread_worker, &input);
    CHECK(created == 0, "create real sibling thread");
    if (created) {
        close(commands[0]); close(commands[1]); close(replies[0]); close(replies[1]);
        return;
    }
    struct observation observed = { .tid = -1, .priority = -2, .error = EIO };
    int received = transfer(replies[0], &observed, sizeof(observed), 0);
    CHECK(received == 0,
          "sibling publishes its TID after clone");
    if (received) {
        struct command quit = { 'Q', 0 };
        (void)transfer(commands[1], &quit, sizeof(quit), 1);
        pthread_join(sibling, NULL);
        close(commands[0]); close(commands[1]); close(replies[0]); close(replies[1]);
        return;
    }
    CHECK_RET(io_set(WHO_THREAD, observed.tid, IO_VALUE(CLASS_BE, 2)), 0, "change sibling thread without changing the leader");
    CHECK_RET(io_get(WHO_THREAD, 0), IO_VALUE(CLASS_BE, 5), "CLONE_THREAD alone does not share I/O context");
    CHECK_RET(io_get(WHO_GROUP, 0), IO_VALUE(CLASS_BE, 2), "group query includes the highest-priority sibling");
    CHECK_RET(io_set(WHO_GROUP, getpgrp(), IO_VALUE(CLASS_BE, 4)), 0, "group selector changes all threads");
    CHECK_RET(io_get(WHO_THREAD, observed.tid), IO_VALUE(CLASS_BE, 4), "group set reaches nonleader TID");
    CHECK_RET(io_get(WHO_THREAD, 0), IO_VALUE(CLASS_BE, 4), "group set reaches leader TID");
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 9)), 0, "set leader hint together with level");
    CHECK_RET(io_set(WHO_THREAD, observed.tid, IO_VALUE(CLASS_BE, 7)), 0, "set sibling priority without a hint");
    CHECK_RET(io_get(WHO_GROUP, 0), IO_VALUE(CLASS_BE, 7), "group aggregate compares the complete unsigned encoded priority");
    CHECK_RET(io_set(WHO_THREAD, observed.tid, 0), 0, "reset sibling to derived priority");
    CHECK_RET(syscall(SYS_setpriority, PRIO_PROCESS, observed.tid, 10), 0, "change sibling nice for effective default priority");
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_IDLE, 0)), 0, "explicit idle leader ranks after derived sibling");
    CHECK_RET(io_get(WHO_THREAD, observed.tid), 0, "raw sibling query preserves unset value");
    CHECK_RET(io_get(WHO_GROUP, 0), IO_VALUE(CLASS_BE, 6), "group query derives unset priority from nice");
    struct command quit = { 'Q', 0 };
    CHECK(transfer(commands[1], &quit, sizeof(quit), 1) == 0, "release sibling through command channel");
    void *result = NULL;
    CHECK(pthread_join(sibling, &result) == 0 && !result, "sibling completes without affecting leader context");
    close(commands[0]); close(commands[1]); close(replies[0]); close(replies[1]);
}

/* Only the leader remains in this private process group. Query both the
 * raw thread setting and the class derived for group selection. */
static void check_scheduler_defaults(void)
{
    CHECK_RET(io_set(WHO_THREAD, 0, 0), 0, "clear explicit priority before policy changes");
    struct sched_param parameter = {0};
    CHECK_RET(syscall(SYS_sched_setscheduler, 0, SCHED_IDLE, &parameter), 0,
              "prepare idle CPU policy for default I/O class");
    CHECK_RET(io_get(WHO_GROUP, 0), IO_VALUE(CLASS_IDLE, 4), "effective I/O class follows idle CPU policy");

    parameter.sched_priority = 1;
    CHECK_RET(syscall(SYS_sched_setscheduler, 0, SCHED_FIFO, &parameter), 0,
              "switch to realtime CPU scheduling");
    CHECK_RET(io_get(WHO_THREAD, 0), 0, "realtime policy leaves raw I/O priority unset");
    CHECK_RET(io_get(WHO_GROUP, 0), IO_VALUE(CLASS_RT, 4), "group derives realtime I/O class");

    parameter.sched_priority = 0;
    CHECK_RET(syscall(SYS_sched_setscheduler, 0, SCHED_OTHER, &parameter), 0,
              "restore normal CPU policy after default class query");
    CHECK_RET(io_get(WHO_GROUP, 0), IO_VALUE(CLASS_BE, 4), "normal policy restores best-effort I/O class");
}

static int set_caps(uint64_t permitted)
{
    struct cap_header header = { .version = 0x20080522 };
    struct cap_data caps[2] = {
        { .effective = (uint32_t)permitted, .permitted = (uint32_t)permitted },
        { .effective = (uint32_t)(permitted >> 32), .permitted = (uint32_t)(permitted >> 32) },
    };
    return (int)syscall(SYS_capset, &header, caps);
}

static int unprivileged_checks(void)
{
    __pass = __fail = 0;
    CHECK_RET(syscall(SYS_setresuid, 1000, 1000, 1000), 0, "prepare ordinary user with no capabilities");
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 0)), 0, "ordinary owner may request highest best-effort level");
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_IDLE, 7)), 0, "ordinary owner may request idle class");
    CHECK_ERR(io_set(0, INT_MAX, IO_VALUE(CLASS_RT, 0)), EPERM, "RT capability rejection precedes invalid selector");
    CHECK_ERR(io_set(WHO_THREAD, INT_MAX, IO_VALUE(CLASS_RT, 0)), EPERM, "RT capability rejection precedes missing target");
    CHECK_ERR(io_set(WHO_THREAD, 1, IO_VALUE(CLASS_BE, 1)), EPERM, "ordinary user cannot set a different real UID");
    CHECK(io_get(WHO_THREAD, 1) >= 0, "priority get does not require UID ownership");
    CHECK_RET(io_set(WHO_USER, 1000, IO_VALUE(CLASS_BE, 3)), 0, "USER selector changes matching real-UID tasks");
    CHECK_RET(io_get(WHO_USER, 0), IO_VALUE(CLASS_BE, 3), "USER zero get selects the caller's real UID");
    CHECK_ERR(io_set(WHO_USER, 0, IO_VALUE(CLASS_BE, 4)), EPERM,
              "Linux 7.1 USER zero set still selects UID zero targets");
    return __fail ? 1 : 0;
}

static int capability_checks(void)
{
    __pass = __fail = 0;
    CHECK_RET(set_caps(0), 0, "drop permitted and effective capability sets");
    CHECK_ERR(io_set(WHO_THREAD, 1, IO_VALUE(CLASS_BE, 1)), EPERM,
              "same-UID target with a larger permitted set is rejected");
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 1)), 0,
              "same-UID equal permitted sets remain allowed");
    return __fail ? 1 : 0;
}

static int admin_rt_checks(void)
{
    __pass = __fail = 0;
    CHECK_RET(set_caps(UINT64_C(1) << CAP_SYS_ADMIN), 0, "retain only CAP_SYS_ADMIN");
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_RT, 2)), 0, "CAP_SYS_ADMIN allows realtime I/O priority");
    return __fail ? 1 : 0;
}

static int nice_rt_checks(void)
{
    __pass = __fail = 0;
    CHECK_RET(set_caps(UINT64_C(1) << CAP_SYS_NICE), 0, "retain only CAP_SYS_NICE");
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_RT, 2)), 0, "CAP_SYS_NICE allows realtime I/O priority");
    CHECK_RET(io_set(WHO_THREAD, 1, IO_VALUE(CLASS_BE, 5)), 0, "CAP_SYS_NICE permits changing a larger target permitted set");
    return __fail ? 1 : 0;
}

static int ownership_tids[3];

static int ownership_child(void)
{
    __pass = __fail = 0;
    CHECK_RET(syscall(SYS_setresuid, 1000, 1001, 1001), 0,
              "prepare distinct caller real and effective UIDs");
    CHECK_RET(io_set(WHO_THREAD, ownership_tids[0], IO_VALUE(CLASS_BE, 1)), 0,
              "target real UID may match caller real UID");
    CHECK_RET(io_set(WHO_THREAD, ownership_tids[1], IO_VALUE(CLASS_BE, 1)), 0,
              "target real UID may match caller effective UID");
    CHECK_ERR(io_set(WHO_THREAD, ownership_tids[2], IO_VALUE(CLASS_BE, 1)), EPERM,
              "target effective UID alone does not authorize priority set");
    return __fail ? 1 : 0;
}

static void check_uid_ownership(void)
{
    struct worker workers[3];
    struct observation initial;
    const int real_uids[] = { 1000, 1001, 1002 };
    const int effective_uids[] = { 1000, 1001, 1001 };
    int ready = 1;
    for (size_t i = 0; i < 3; i++) {
        workers[i] = start_worker(0, real_uids[i], effective_uids[i], &initial);
        if (workers[i].pid < 0)
            ready = 0;
        else
            ownership_tids[i] = initial.tid;
    }
    CHECK(ready, "prepare distinct target UID snapshots");
    if (ready)
        fork_check(ownership_child, "I/O priority ownership uses the Linux real/effective UID rule");
    for (size_t i = 0; i < 3; i++)
        finish_worker(&workers[i]);
}

static int group_failure_child(void)
{
    __pass = __fail = 0;
    CHECK_RET(setpgid(0, 0), 0, "prepare a private process group for partial failure");
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 6)), 0, "set group leader baseline priority");
    struct observation initial;
    struct worker foreign = start_worker(0, 1001, 1001, &initial);
    if (foreign.pid > 0) {
        /* Bookend the foreign member with owned members. Linux's reverse
         * group insertion order and Starry's PID snapshot order both reach
         * an owned member first; neither specific member is required. */
        struct worker owned = start_worker(0, 1000, 1000, &initial);
        if (owned.pid < 0) {
            finish_worker(&foreign);
            return 1;
        }
        CHECK_RET(syscall(SYS_setresuid, 1000, 1000, 1000), 0,
                  "drop group leader to an ordinary distinct UID");
        CHECK_ERR(io_set(WHO_GROUP, 0, IO_VALUE(CLASS_BE, 1)), EPERM,
                  "group update stops on the first unauthorized member");
        long owned_child = worker_command(&owned, 'G', 0).priority;
        CHECK(io_get(WHO_THREAD, 0) == IO_VALUE(CLASS_BE, 1) ||
              owned_child == IO_VALUE(CLASS_BE, 1),
              "group failure preserves an already changed authorized prefix");
        CHECK(worker_command(&foreign, 'G', 0).priority == IO_VALUE(CLASS_BE, 6),
              "unauthorized group member keeps its old priority");
        finish_worker(&owned);
        finish_worker(&foreign);
    }
    return __fail ? 1 : 0;
}

static void *exec_sibling(void *unused)
{
    (void)unused;
    if (io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 1)))
        return (void *)1;
    execl("/proc/self/exe", "test-ioprio", "--exec-check", "16385", NULL);
    return (void *)1;
}

static int nonleader_exec_child(void)
{
    pthread_t thread;
    if (io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 7)) ||
        pthread_create(&thread, NULL, exec_sibling, NULL))
        return 1;
    /* Successful exec replaces this process while the leader waits. */
    pthread_join(thread, NULL);
    return 1;
}

static void check_exec_and_exit(void)
{
    CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 3)), 0, "prepare inherited exec priority");
    fflush(NULL);
    pid_t child = fork();
    CHECK(child >= 0, "fork exec priority fixture");
    if (!child) {
        execl("/proc/self/exe", "test-ioprio", "--exec-check", "16387", NULL);
        _exit(127);
    }
    if (child > 0) {
        int status;
        CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
              WEXITSTATUS(status) == 0, "exec preserves the executing thread I/O priority");
    }
    fork_check(nonleader_exec_child, "nonleader exec retains its own rather than the former leader priority");
    struct observation initial;
    struct worker shared = start_worker(CLONE_IO, -1, -1, &initial);
    if (shared.pid > 0) {
        struct command command = { 'X', 0 };
        CHECK(transfer(shared.command_fd, &command, sizeof(command), 1) == 0,
              "request exec of a shared I/O context owner");
        int status;
        CHECK(waitpid(shared.pid, &status, 0) == shared.pid && WIFEXITED(status) &&
              WEXITSTATUS(status) == 0, "shared context exec helper completes");
        CHECK_RET(io_get(WHO_THREAD, 0), IO_VALUE(CLASS_BE, 6), "exec preserves CLONE_IO sharing with the parent");
        close(shared.command_fd); close(shared.reply_fd);
        munmap(shared.stack, STACK_SIZE);
    }
    struct worker retired = start_worker(0, -1, -1, &initial);
    if (retired.pid > 0) {
        struct command quit = { 'Q', 0 };
        CHECK(transfer(retired.command_fd, &quit, sizeof(quit), 1) == 0,
              "request retirement through a pipe event");
        close(retired.command_fd); close(retired.reply_fd);
        siginfo_t info = {0};
        CHECK(waitid(P_PID, (id_t)retired.pid, &info, WEXITED | WNOWAIT) == 0 &&
              info.si_code == CLD_EXITED && info.si_status == 0, "observe the exited unreaped worker");
        CHECK_RET(io_get(WHO_THREAD, retired.pid), 0, "exited task has detached its raw I/O context");
        CHECK_RET(io_set(WHO_THREAD, retired.pid, IO_VALUE(CLASS_BE, 1)), 0,
                  "authorized set on an exited task succeeds without attaching a context");
        CHECK_RET(io_get(WHO_THREAD, retired.pid), 0, "late set does not resurrect an exited context");
        CHECK_RET(io_set(WHO_THREAD, 0, IO_VALUE(CLASS_IDLE, 0)), 0,
                  "isolate the retired leader effective-default observation");
        CHECK_RET(io_get(WHO_GROUP, 0), IO_VALUE(CLASS_BE, 4),
                  "group query includes the unreaped leader's effective default priority");
        int status;
        CHECK(waitpid(retired.pid, &status, 0) == retired.pid && WIFEXITED(status), "reap the retired worker");
        CHECK_ERR(io_get(WHO_THREAD, retired.pid), ESRCH, "reaped identity no longer accepts priority lookup");
        munmap(retired.stack, STACK_SIZE);
    }
}

static int isolated_suite(void *unused)
{
    (void)unused;
    setvbuf(stdout, NULL, _IONBF, 0);
    TEST_START("ioprio");
    CHECK(signal(SIGPIPE, SIG_IGN) != SIG_ERR, "report broken fixture pipes as failures");
    CHECK_RET(setsid(), 1, "isolate priority group and user selection in a private PID namespace");
    check_encoding();
    check_context_inheritance();
    CHECK_RET(io_set(WHO_THREAD, 0, 0), 0, "prepare fork with no inherited context");
    fork_check(no_context_child, "absent-context CLONE_IO behavior is isolated");
    check_threads_and_groups();
    check_scheduler_defaults();
    fork_check(inherited_group_namespace_child, "PGRP membership and USER PID visibility remain distinct");
    fork_check(unprivileged_checks, "ordinary user permissions and USER selection match Linux");
    fork_check(capability_checks, "capability subset permission remains enforced");
    fork_check(admin_rt_checks, "CAP_SYS_ADMIN realtime I/O checks pass");
    fork_check(nice_rt_checks, "CAP_SYS_NICE realtime and target permissions pass");
    check_uid_ownership();
    fork_check(group_failure_child, "mixed-UID group failure preserves the unauthorized member");
    check_exec_and_exit();
    TEST_DONE();
}

int main(int argc, char **argv)
{
    if (argc == 2 && !strcmp(argv[1], "--exec-shared-set"))
        return io_set(WHO_THREAD, 0, IO_VALUE(CLASS_BE, 6)) == 0 ? 0 : 1;
    if (argc == 3 && !strcmp(argv[1], "--exec-check")) {
        long expected = strtol(argv[2], NULL, 10);
        long actual = io_get(WHO_THREAD, 0);
        printf("IOPRIO_EXEC_CHECK expected=%ld actual=%ld\n", expected, actual);
        return actual == expected ? 0 : 1;
    }
    void *stack = mmap(NULL, STACK_SIZE, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (stack == MAP_FAILED)
        return 1;
    fflush(NULL);
    pid_t child = clone(isolated_suite, (char *)stack + STACK_SIZE,
                        CLONE_NEWPID | SIGCHLD, NULL);
    int status;
    int result = child > 0 && waitpid(child, &status, 0) == child &&
                 WIFEXITED(status) && WEXITSTATUS(status) == 0;
    if (!result)
        fprintf(stderr, "IOPRIO_SUITE_FAILED child=%d errno=%d\n", child, errno);
    munmap(stack, STACK_SIZE);
    return result ? 0 : 1;
}
