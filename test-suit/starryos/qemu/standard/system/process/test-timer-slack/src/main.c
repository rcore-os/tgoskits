#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

#define CHECK(condition, message) do { \
    if (!(condition)) { \
        fprintf(stderr, "FAIL: %s (line %d, errno %d)\n", message, __LINE__, errno); \
        _exit(1); \
    } \
    printf("PASS: %s\n", message); \
} while (0)

static const unsigned long parent_slack = 230001;
static const unsigned long private_slack = 710003;
static int to_worker[2], from_worker[2];

static long get_slack(void)
{
    /* These options ignore unused arguments. Keep the full machine-word result. */
    return syscall(SYS_prctl, PR_GET_TIMERSLACK, 1UL, 2UL, 3UL, 4UL);
}

static void set_slack(unsigned long value)
{
    CHECK(syscall(SYS_prctl, PR_SET_TIMERSLACK, value, 2UL, 3UL, 4UL) == 0,
          "set timer slack accepts unused arguments");
}

static void transfer(int fd, void *buffer, size_t length, int writing)
{
    unsigned char *cursor = buffer;
    while (length) {
        ssize_t count = writing ? write(fd, cursor, length) : read(fd, cursor, length);
        CHECK(count > 0, "thread handshake makes progress");
        cursor += count;
        length -= (size_t)count;
    }
}

static void signal_worker(void)
{
    char token = 0;
    transfer(to_worker[1], &token, sizeof(token), 1);
}

static void await_parent(void)
{
    char token;
    transfer(to_worker[0], &token, sizeof(token), 0);
}

static void worker_ready(void)
{
    char token = 0;
    transfer(from_worker[1], &token, sizeof(token), 1);
}

static void await_worker(void)
{
    char token;
    transfer(from_worker[0], &token, sizeof(token), 0);
}

static void set_policy(pid_t tid, int policy)
{
    struct sched_param param = { .sched_priority = (policy & ~SCHED_RESET_ON_FORK) == SCHED_OTHER ? 0 : 1 };
    CHECK(syscall(SYS_sched_setscheduler, tid, policy, &param) == 0,
          "scheduler policy transition succeeds");
}

static void *worker(void *unused)
{
    (void)unused;
    CHECK(get_slack() == (long)parent_slack, "new thread inherits caller effective slack");
    set_slack(private_slack);
    pid_t tid = (pid_t)syscall(SYS_gettid);
    transfer(from_worker[1], &tid, sizeof(tid), 1);
    await_parent();
    CHECK(get_slack() == 0, "remote RT transition clears target thread slack");
    set_slack(private_slack);
    CHECK(get_slack() == 0, "RT thread ignores timer slack writes");
    worker_ready();
    await_parent();
    CHECK(get_slack() == (long)parent_slack,
          "remote normal transition restores target creation default");
    set_slack(private_slack);
    set_slack(0);
    CHECK(get_slack() == (long)parent_slack, "thread reset uses its inherited default");
    return NULL;
}

static void test_thread_isolation(void)
{
    CHECK(pipe(to_worker) == 0 && pipe(from_worker) == 0, "create thread handshake pipes");
    pthread_t thread;
    CHECK(pthread_create(&thread, NULL, worker, NULL) == 0, "create real sharing thread");
    pid_t tid;
    transfer(from_worker[0], &tid, sizeof(tid), 0);
    CHECK(get_slack() == (long)parent_slack, "worker timer slack change stays private");
    set_policy(tid, SCHED_FIFO);
    signal_worker();
    await_worker();
    CHECK(get_slack() == (long)parent_slack, "remote policy transition preserves caller slack");
    set_policy(tid, SCHED_OTHER);
    signal_worker();
    CHECK(pthread_join(thread, NULL) == 0, "join worker after policy and reset lifecycle");
    close(to_worker[0]);
    close(to_worker[1]);
    close(from_worker[0]);
    close(from_worker[1]);
}

static void wait_child(pid_t child)
{
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "child lifecycle completed successfully");
}

static void test_fork_exec(void)
{
    pid_t child = fork();
    CHECK(child >= 0, "fork succeeds");
    if (child == 0) {
        CHECK(get_slack() == (long)parent_slack, "fork inherits caller effective slack");
        set_slack(private_slack);
        char *args[] = { "test-timer-slack", "--after-exec", NULL };
        syscall(SYS_execve, "/proc/self/exe", args, environ);
        CHECK(0, "exec timer slack lifecycle continuation");
    }
    wait_child(child);
    CHECK(get_slack() == (long)parent_slack, "fork and exec leave parent slack unchanged");
}

struct sched_attr_v0 {
    uint32_t size, policy;
    uint64_t flags;
    int32_t nice;
    uint32_t priority;
    uint64_t runtime, deadline, period;
};
_Static_assert(sizeof(struct sched_attr_v0) == 48, "Linux sched_attr v0 layout");

static void test_policy_lifecycle(long initial)
{
    struct sched_attr_v0 attr = { .size = sizeof(attr), .policy = SCHED_RR, .priority = 1 };
    CHECK(syscall(SYS_sched_setattr, 0, &attr, 0) == 0, "sched_setattr enters RT policy");
    CHECK(get_slack() == 0, "sched_setattr clears effective timer slack");
    set_slack(private_slack);
    CHECK(get_slack() == 0, "sched_setattr RT policy ignores SET_TIMERSLACK");
    attr.policy = SCHED_OTHER;
    attr.priority = 0;
    CHECK(syscall(SYS_sched_setattr, 0, &attr, 0) == 0, "sched_setattr returns to normal policy");
    CHECK(get_slack() == initial, "normal policy restores creation default rather than old custom slack");

    set_policy(0, SCHED_FIFO | SCHED_RESET_ON_FORK);
    pid_t child = fork();
    CHECK(child >= 0, "fork from reset-on-fork RT parent");
    if (child == 0) {
        CHECK(syscall(SYS_sched_getscheduler, 0) == SCHED_OTHER, "child resets RT scheduling policy");
        CHECK(get_slack() == 0, "reset-on-fork child inherits effective zero slack");
        set_slack(private_slack);
        CHECK(get_slack() == (long)private_slack, "normal child accepts its private slack");
        set_slack(0);
        CHECK(get_slack() == 0, "normal child reset preserves inherited zero default");
        _exit(0);
    }
    wait_child(child);
    set_policy(0, SCHED_OTHER);
    CHECK(get_slack() == initial, "parent leaving RT restores its own creation default");
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc == 2 && strcmp(argv[1], "--after-exec") == 0) {
        CHECK(get_slack() == (long)private_slack, "exec preserves current timer slack");
        set_slack(0);
        CHECK(get_slack() == (long)parent_slack, "exec preserves inherited creation default");
        return 0;
    }
    CHECK(argc == 1, "valid lifecycle test invocation");
    long initial = get_slack();
    CHECK(initial >= 0, "get initial thread timer slack succeeds");
    printf("INITIAL_TIMER_SLACK_NS=%ld\n", initial);
    unsigned long wide = (1UL << 32) + 17;
    set_slack(wide);
    CHECK(get_slack() == (long)wide, "timer slack preserves values wider than C int");
    set_slack(0);
    CHECK(get_slack() == initial, "zero resets initial thread creation default");
    set_slack(parent_slack);
    struct sched_param invalid = { .sched_priority = 0 };
    errno = 0;
    CHECK(syscall(SYS_sched_setscheduler, 0, SCHED_FIFO, &invalid) == -1 && errno == EINVAL,
          "invalid scheduler transition is rejected");
    CHECK(get_slack() == (long)parent_slack, "failed policy transition preserves timer slack");
    test_thread_isolation();
    test_fork_exec();
    test_policy_lifecycle(initial);
    puts("TIMER_SLACK_LIFECYCLE_PASSED");
    return 0;
}
