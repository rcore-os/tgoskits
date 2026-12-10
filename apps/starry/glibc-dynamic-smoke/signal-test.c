#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void require(int cond, const char *msg) {
    if (!cond) {
        fprintf(stderr, "FAIL: %s (errno=%d: %s)\n", msg, errno, strerror(errno));
        exit(1);
    }
}

static volatile sig_atomic_t usr1_seen = 0;
static volatile sig_atomic_t usr1_signo = 0;
static volatile sig_atomic_t usr1_pipe_wr = -1;
static volatile sig_atomic_t usr2_seen = 0;
static __thread volatile sig_atomic_t thread_usr2_seen = 0;
static pthread_mutex_t usr2_ready_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t usr2_ready_cv = PTHREAD_COND_INITIALIZER;
static int usr2_ready = 0;

static void usr1_handler(int sig, siginfo_t *info, void *ucontext) {
    (void)ucontext;
    volatile char stack_probe = 0;
    uintptr_t sp_addr = (uintptr_t)&stack_probe;
    int fd = usr1_pipe_wr;
    if (fd >= 0) {
        ssize_t n = write(fd, &sp_addr, sizeof(sp_addr));
        (void)n;
    }
    usr1_seen = 1;
    usr1_signo = info ? info->si_signo : sig;
}

static void usr2_handler(int sig) {
    (void)sig;
    thread_usr2_seen = 1;
    usr2_seen = 1;
}

static void *sig_worker_main(void *arg) {
    (void)arg;
    require(pthread_mutex_lock(&usr2_ready_mu) == 0, "lock usr2_ready_mu in worker");
    usr2_ready = 1;
    require(pthread_cond_signal(&usr2_ready_cv) == 0, "signal usr2_ready_cv");
    require(pthread_mutex_unlock(&usr2_ready_mu) == 0, "unlock usr2_ready_mu in worker");
    while (!usr2_seen) {
        usleep(1000);
    }
    require(thread_usr2_seen == 1, "SIGUSR2 delivered to worker thread");
    return NULL;
}

int main(void) {
    int usr1_pipe[2] = {-1, -1};
    require(pipe(usr1_pipe) == 0, "pipe for SIGUSR1 stack probe");
    usr1_pipe_wr = usr1_pipe[1];

    stack_t alt = {0};
    alt.ss_sp = malloc(SIGSTKSZ);
    require(alt.ss_sp != NULL, "malloc sigaltstack");
    alt.ss_size = SIGSTKSZ;
    alt.ss_flags = 0;
    require(sigaltstack(&alt, NULL) == 0, "sigaltstack");

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = usr1_handler;
    sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
    sigemptyset(&sa.sa_mask);
    require(sigaction(SIGUSR1, &sa, NULL) == 0, "sigaction SIGUSR1");

    sigset_t mask, pending;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    require(sigprocmask(SIG_BLOCK, &mask, NULL) == 0, "block SIGUSR1");
    require(kill(getpid(), SIGUSR1) == 0, "raise SIGUSR1 while blocked");
    require(usr1_seen == 0, "blocked SIGUSR1 not delivered yet");
    sigemptyset(&pending);
    require(sigpending(&pending) == 0 && sigismember(&pending, SIGUSR1) == 1,
            "blocked SIGUSR1 appears in sigpending");
    require(sigprocmask(SIG_UNBLOCK, &mask, NULL) == 0, "unblock SIGUSR1");
    require(usr1_seen == 1 && usr1_signo == SIGUSR1, "unblocked SIGUSR1 delivered with siginfo");

    uintptr_t usr1_sp_addr = 0;
    require(read(usr1_pipe[0], &usr1_sp_addr, sizeof(usr1_sp_addr)) == (ssize_t)sizeof(usr1_sp_addr),
            "read SIGUSR1 handler stack probe address");
    uintptr_t alt_lo = (uintptr_t)alt.ss_sp;
    uintptr_t alt_hi = alt_lo + alt.ss_size;
    require(usr1_sp_addr >= alt_lo && usr1_sp_addr < alt_hi,
            "SIGUSR1 handler executed on alternate signal stack");
    usr1_pipe_wr = -1;
    require(close(usr1_pipe[0]) == 0 && close(usr1_pipe[1]) == 0, "close SIGUSR1 stack probe pipe");

    struct sigaction sa2;
    memset(&sa2, 0, sizeof(sa2));
    sa2.sa_handler = usr2_handler;
    sigemptyset(&sa2.sa_mask);
    require(sigaction(SIGUSR2, &sa2, NULL) == 0, "sigaction SIGUSR2");

    pthread_t sig_thr;
    require(pthread_create(&sig_thr, NULL, sig_worker_main, NULL) == 0,
            "pthread_create signal worker");
    require(pthread_mutex_lock(&usr2_ready_mu) == 0, "lock usr2_ready_mu in main");
    while (!usr2_ready) {
        require(pthread_cond_wait(&usr2_ready_cv, &usr2_ready_mu) == 0,
                "wait usr2_ready_cv");
    }
    require(pthread_mutex_unlock(&usr2_ready_mu) == 0, "unlock usr2_ready_mu in main");
    require(pthread_kill(sig_thr, SIGUSR2) == 0, "pthread_kill SIGUSR2");
    require(pthread_join(sig_thr, NULL) == 0, "pthread_join signal worker");
    require(usr2_seen == 1 && thread_usr2_seen == 0,
            "SIGUSR2 delivered to target worker thread, not main thread");

    stack_t disable = {0};
    disable.ss_flags = SS_DISABLE;
    require(sigaltstack(&disable, NULL) == 0, "disable sigaltstack");
    free(alt.ss_sp);
    printf("signal test OK\n");
    return 0;
}
