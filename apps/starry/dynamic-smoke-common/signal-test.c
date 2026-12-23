#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static void require(int cond, const char *msg) {
    if (!cond) {
        fprintf(stderr, "FAIL: %s (errno=%d: %s)\n", msg, errno, strerror(errno));
        exit(1);
    }
}

struct usr1_report {
    uintptr_t sp_addr;
    int signo;
};

/* Per-thread async-signal-safe pipe write descriptors. */
static __thread volatile sig_atomic_t tls_usr1_pipe_wr = -1;
static __thread volatile sig_atomic_t tls_usr2_pipe_wr = -1;

static pthread_mutex_t usr2_ready_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t usr2_ready_cv = PTHREAD_COND_INITIALIZER;
static int usr2_ready = 0;

struct usr2_worker_ctx {
    int pipe_rd;
    int pipe_wr;
    int timeout_ms;
    int received_ok;
    unsigned char received_byte;
};

static int64_t monotonic_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return -1;
    }
    return (int64_t)ts.tv_sec * 1000 + (int64_t)(ts.tv_nsec / 1000000);
}

static void write_all_signal_safe(int fd, const void *buf, size_t len) {
    const unsigned char *p = (const unsigned char *)buf;
    size_t done = 0;
    while (done < len) {
        ssize_t n = write(fd, p + done, len - done);
        if (n > 0) {
            done += (size_t)n;
        } else if (n == -1 && errno == EINTR) {
            continue;
        } else {
            break;
        }
    }
}

/* Read exactly len bytes within timeout_ms; returns 0 on success, -1 on timeout/EOF/error. */
static int read_exact_with_timeout(int fd, void *buf, size_t len, int timeout_ms) {
    unsigned char *p = (unsigned char *)buf;
    size_t done = 0;
    int64_t deadline = monotonic_ms();
    if (deadline < 0) {
        return -1;
    }
    deadline += timeout_ms;

    while (done < len) {
        int64_t now = monotonic_ms();
        if (now < 0) {
            return -1;
        }
        int64_t rem = deadline - now;
        if (rem <= 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        struct pollfd pfd;
        pfd.fd = fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int pr = poll(&pfd, 1, (int)rem);
        if (pr < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (pr == 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        if ((pfd.revents & POLLIN) == 0) {
            errno = EIO;
            return -1;
        }
        ssize_t n = read(fd, p + done, len - done);
        if (n > 0) {
            done += (size_t)n;
        } else if (n == -1 && errno == EINTR) {
            continue;
        } else {
            if (n == 0) {
                errno = EPIPE;
            }
            return -1;
        }
    }
    return 0;
}

/* Returns 0 if no data arrives within timeout_ms, -1 if unexpected data or error occurs. */
static int expect_no_data(int fd, int timeout_ms) {
    int64_t deadline = monotonic_ms();
    if (deadline < 0) {
        return -1;
    }
    deadline += timeout_ms;

    for (;;) {
        int64_t now = monotonic_ms();
        if (now < 0) {
            return -1;
        }
        int64_t rem = deadline - now;
        if (rem <= 0) {
            return 0;
        }
        struct pollfd pfd;
        pfd.fd = fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int pr = poll(&pfd, 1, (int)rem);
        if (pr < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (pr == 0) {
            return 0;
        }
        return -1;
    }
}

static void usr1_handler(int sig, siginfo_t *info, void *ucontext) {
    (void)ucontext;
    int saved_errno = errno;
    volatile char stack_probe = 0;
    struct usr1_report rep;
    rep.sp_addr = (uintptr_t)&stack_probe;
    rep.signo = info ? info->si_signo : sig;
    int fd = (int)tls_usr1_pipe_wr;
    if (fd >= 0) {
        write_all_signal_safe(fd, &rep, sizeof(rep));
    }
    errno = saved_errno;
}

static void usr2_handler(int sig) {
    int saved_errno = errno;
    int fd = (int)tls_usr2_pipe_wr;
    if (fd >= 0) {
        unsigned char b = (unsigned char)sig;
        write_all_signal_safe(fd, &b, 1);
    }
    errno = saved_errno;
}

static void *sig_worker_main(void *arg) {
    struct usr2_worker_ctx *ctx = (struct usr2_worker_ctx *)arg;

    /* Explicitly ensure SIGUSR2 is unblocked on worker before publishing readiness. */
    sigset_t usr2_mask;
    sigemptyset(&usr2_mask);
    sigaddset(&usr2_mask, SIGUSR2);
    require(pthread_sigmask(SIG_UNBLOCK, &usr2_mask, NULL) == 0,
            "unblock SIGUSR2 in worker");

    tls_usr2_pipe_wr = ctx->pipe_wr;

    require(pthread_mutex_lock(&usr2_ready_mu) == 0, "lock usr2_ready_mu in worker");
    usr2_ready = 1;
    require(pthread_cond_signal(&usr2_ready_cv) == 0, "signal usr2_ready_cv");
    require(pthread_mutex_unlock(&usr2_ready_mu) == 0, "unlock usr2_ready_mu in worker");

    unsigned char b = 0;
    if (read_exact_with_timeout(ctx->pipe_rd, &b, 1, ctx->timeout_ms) == 0) {
        ctx->received_ok = 1;
        ctx->received_byte = b;
    } else {
        ctx->received_ok = 0;
    }

    tls_usr2_pipe_wr = -1;
    return NULL;
}

static void test_sigusr1_altstack_and_mask(void) {
    int usr1_pipe[2] = {-1, -1};
    require(pipe(usr1_pipe) == 0, "pipe for SIGUSR1 report");
    tls_usr1_pipe_wr = usr1_pipe[1];

    stack_t alt = {0};
    alt.ss_sp = malloc(SIGSTKSZ);
    require(alt.ss_sp != NULL, "malloc sigaltstack");
    alt.ss_size = SIGSTKSZ;
    alt.ss_flags = 0;
    require(sigaltstack(&alt, NULL) == 0, "sigaltstack");

    struct sigaction sa, old_sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = usr1_handler;
    sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
    sigemptyset(&sa.sa_mask);
    require(sigaction(SIGUSR1, &sa, &old_sa) == 0, "sigaction SIGUSR1");

    sigset_t mask, pending;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    require(pthread_sigmask(SIG_BLOCK, &mask, NULL) == 0, "block SIGUSR1");
    require(kill(getpid(), SIGUSR1) == 0, "raise SIGUSR1 while blocked");
    require(expect_no_data(usr1_pipe[0], 20) == 0, "blocked SIGUSR1 not delivered yet");
    sigemptyset(&pending);
    require(sigpending(&pending) == 0 && sigismember(&pending, SIGUSR1) == 1,
            "blocked SIGUSR1 appears in sigpending");

    require(pthread_sigmask(SIG_UNBLOCK, &mask, NULL) == 0, "unblock SIGUSR1");

    struct usr1_report rep;
    memset(&rep, 0, sizeof(rep));
    require(read_exact_with_timeout(usr1_pipe[0], &rep, sizeof(rep), 2000) == 0,
            "bounded read of SIGUSR1 report from pipe");
    require(rep.signo == SIGUSR1, "unblocked SIGUSR1 delivered with siginfo");
    uintptr_t alt_lo = (uintptr_t)alt.ss_sp;
    uintptr_t alt_hi = alt_lo + alt.ss_size;
    require(rep.sp_addr >= alt_lo && rep.sp_addr < alt_hi,
            "SIGUSR1 handler executed on alternate signal stack");
    require(expect_no_data(usr1_pipe[0], 20) == 0, "SIGUSR1 delivered exactly once");

    require(sigaction(SIGUSR1, &old_sa, NULL) == 0, "restore SIGUSR1 action");
    tls_usr1_pipe_wr = -1;
    require(close(usr1_pipe[0]) == 0 && close(usr1_pipe[1]) == 0, "close SIGUSR1 pipe");

    stack_t disable = {0};
    disable.ss_flags = SS_DISABLE;
    require(sigaltstack(&disable, NULL) == 0, "disable sigaltstack");
    free(alt.ss_sp);
}

static void test_sigusr2_target_thread(void) {
    int main_pipe[2] = {-1, -1};
    int worker_pipe[2] = {-1, -1};
    require(pipe(main_pipe) == 0, "pipe for main SIGUSR2 check");
    require(pipe(worker_pipe) == 0, "pipe for worker SIGUSR2 check");

    /* Explicitly unblock SIGUSR2 on main so misdelivery to main is observable. */
    sigset_t usr2_mask;
    sigemptyset(&usr2_mask);
    sigaddset(&usr2_mask, SIGUSR2);
    require(pthread_sigmask(SIG_UNBLOCK, &usr2_mask, NULL) == 0,
            "unblock SIGUSR2 in main");

    tls_usr2_pipe_wr = main_pipe[1];

    struct sigaction sa2, old_sa2;
    memset(&sa2, 0, sizeof(sa2));
    sa2.sa_handler = usr2_handler;
    sigemptyset(&sa2.sa_mask);
    require(sigaction(SIGUSR2, &sa2, &old_sa2) == 0, "sigaction SIGUSR2");

    struct usr2_worker_ctx wctx;
    memset(&wctx, 0, sizeof(wctx));
    wctx.pipe_rd = worker_pipe[0];
    wctx.pipe_wr = worker_pipe[1];
    wctx.timeout_ms = 2000;

    pthread_t sig_thr;
    require(pthread_create(&sig_thr, NULL, sig_worker_main, &wctx) == 0,
            "pthread_create signal worker");

    require(pthread_mutex_lock(&usr2_ready_mu) == 0, "lock usr2_ready_mu in main");
    while (!usr2_ready) {
        require(pthread_cond_wait(&usr2_ready_cv, &usr2_ready_mu) == 0,
                "wait usr2_ready_cv");
    }
    require(pthread_mutex_unlock(&usr2_ready_mu) == 0, "unlock usr2_ready_mu in main");

    /* Optional fault-injection hooks for bounded negative-path self-tests on Linux. */
    const char *force_misdeliver = getenv("STARRY_TEST_FORCE_MISDELIVER_SIGUSR2");
    const char *force_drop = getenv("STARRY_TEST_FORCE_DROP_SIGUSR2");
    if (force_misdeliver != NULL && strcmp(force_misdeliver, "1") == 0) {
        require(pthread_kill(pthread_self(), SIGUSR2) == 0,
                "fault-inject SIGUSR2 to main thread");
    } else if (force_drop != NULL && strcmp(force_drop, "1") == 0) {
        /* Intentionally do not send SIGUSR2 to verify bounded timeout failure. */
    } else {
        require(pthread_kill(sig_thr, SIGUSR2) == 0, "pthread_kill SIGUSR2 to worker");
    }

    require(pthread_join(sig_thr, NULL) == 0, "pthread_join signal worker");

    int main_untouched = (expect_no_data(main_pipe[0], 50) == 0);
    int worker_ok = (wctx.received_ok == 1 && wctx.received_byte == (unsigned char)SIGUSR2);

    require(sigaction(SIGUSR2, &old_sa2, NULL) == 0, "restore SIGUSR2 action");
    tls_usr2_pipe_wr = -1;
    require(close(main_pipe[0]) == 0 && close(main_pipe[1]) == 0, "close main SIGUSR2 pipe");
    require(close(worker_pipe[0]) == 0 && close(worker_pipe[1]) == 0, "close worker SIGUSR2 pipe");

    require(main_untouched, "SIGUSR2 was NOT misdelivered to main thread");
    require(worker_ok, "SIGUSR2 delivered to target worker thread within timeout");
}

int main(void) {
    test_sigusr1_altstack_and_mask();
    test_sigusr2_target_thread();
    printf("signal test OK\n");
    return 0;
}
