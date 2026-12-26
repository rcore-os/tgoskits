#define _GNU_SOURCE

#include <errno.h>
#include <inttypes.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum {
    PARENT_SLEEP_NS = 100 * 1000 * 1000,
};

struct preemption_state {
    _Atomic int child_entered;
    _Atomic int stop_spin;
};

static uint64_t monotonic_time_ns(void)
{
    struct timespec now;

    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
        return 0;
    }
    return (uint64_t)now.tv_sec * UINT64_C(1000000000) + (uint64_t)now.tv_nsec;
}

static int sleep_ns(long nanoseconds)
{
    const struct timespec requested = {
        .tv_sec = nanoseconds / 1000000000L,
        .tv_nsec = nanoseconds % 1000000000L,
    };
    struct timespec remaining = requested;

    while (nanosleep(&remaining, &remaining) != 0) {
        if (errno != EINTR) {
            return -1;
        }
    }
    return 0;
}

static int read_child_ready(int ready_fd)
{
    char ready = '\0';

    for (;;) {
        const ssize_t read_len = read(ready_fd, &ready, sizeof(ready));
        if (read_len == 1) {
            return ready == 'R' ? 0 : -1;
        }
        if (read_len == -1 && errno == EINTR) {
            continue;
        }
        return -1;
    }
}

static void spin_until_stopped(struct preemption_state *state)
{
    atomic_store_explicit(&state->child_entered, 1, memory_order_release);
    while (atomic_load_explicit(&state->stop_spin, memory_order_acquire) == 0) {
        __asm__ volatile("pause" ::: "memory");
    }
}

static int reap_child(pid_t child, struct preemption_state *state, int force_kill)
{
    int status = 0;

    if (state != NULL) {
        atomic_store_explicit(&state->stop_spin, 1, memory_order_release);
    }
    if (force_kill && kill(child, SIGKILL) != 0 && errno != ESRCH) {
        return -1;
    }

    while (waitpid(child, &status, 0) != child) {
        if (errno != EINTR) {
            return -1;
        }
    }
    return 0;
}

static int verify_nanosleep_wakes_while_child_spins(void)
{
    int ready_pipe[2] = {-1, -1};
    int start_pipe[2] = {-1, -1};
    struct preemption_state *state = MAP_FAILED;
    pid_t child = -1;
    int result = -1;

    state = mmap(NULL, sizeof(*state), PROT_READ | PROT_WRITE,
                 MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (state == MAP_FAILED) {
        perror("mmap");
        return -1;
    }
    atomic_store_explicit(&state->child_entered, 0, memory_order_relaxed);
    atomic_store_explicit(&state->stop_spin, 0, memory_order_relaxed);

    if (pipe(ready_pipe) != 0) {
        perror("pipe");
        goto out;
    }
    if (pipe(start_pipe) != 0) {
        perror("pipe");
        goto out;
    }

    child = fork();
    if (child < 0) {
        perror("fork");
        goto out;
    }
    if (child == 0) {
        close(ready_pipe[0]);
        close(start_pipe[1]);
        if (write(ready_pipe[1], "R", 1) != 1) {
            _exit(1);
        }
        close(ready_pipe[1]);
        if (read_child_ready(start_pipe[0]) != 0) {
            _exit(1);
        }
        close(start_pipe[0]);
        spin_until_stopped(state);
        _exit(0);
    }

    close(ready_pipe[1]);
    ready_pipe[1] = -1;
    close(start_pipe[0]);
    start_pipe[0] = -1;
    if (read_child_ready(ready_pipe[0]) != 0) {
        fprintf(stderr, "FAIL: child did not enter its CPU-bound user loop\n");
        goto out;
    }
    close(ready_pipe[0]);
    ready_pipe[0] = -1;

    const uint64_t started = monotonic_time_ns();
    if (started == 0 || write(start_pipe[1], "R", 1) != 1 ||
        sleep_ns(PARENT_SLEEP_NS) != 0) {
        perror("nanosleep");
        goto out;
    }
    close(start_pipe[1]);
    start_pipe[1] = -1;
    const uint64_t finished = monotonic_time_ns();
    if (finished == 0 || finished < started) {
        fprintf(stderr, "FAIL: CLOCK_MONOTONIC did not provide a valid sleep duration\n");
        goto out;
    }

    if (atomic_load_explicit(&state->child_entered, memory_order_acquire) == 0) {
        fprintf(stderr, "FAIL: child never entered its CPU-bound spin loop\n");
        goto out;
    }
    if (waitpid(child, NULL, WNOHANG) != 0) {
        fprintf(stderr,
                "FAIL: child stopped spinning before the parent woke; "
                "timer preemption was not exercised\n");
        goto out;
    }

    const uint64_t elapsed_ns = finished - started;
    printf("PASS: nanosleep parent woke after %" PRIu64
           " ns while the same-CPU child was CPU-bound\n",
           elapsed_ns);
    result = 0;

out:
    if (ready_pipe[0] >= 0) {
        close(ready_pipe[0]);
    }
    if (ready_pipe[1] >= 0) {
        close(ready_pipe[1]);
    }
    if (start_pipe[0] >= 0) {
        close(start_pipe[0]);
    }
    if (start_pipe[1] >= 0) {
        close(start_pipe[1]);
    }
    if (child > 0 && reap_child(child, state == MAP_FAILED ? NULL : state, result != 0) != 0) {
        perror("reap child");
        result = -1;
    }
    if (state != MAP_FAILED) {
        munmap(state, sizeof(*state));
    }
    return result;
}

int main(void)
{
    if (verify_nanosleep_wakes_while_child_spins() != 0) {
        printf("STARRY_TIMER_PREEMPTION_X86_FAILED\n");
        return 1;
    }

    printf("STARRY_TIMER_PREEMPTION_X86_PASSED\n");
    return 0;
}
