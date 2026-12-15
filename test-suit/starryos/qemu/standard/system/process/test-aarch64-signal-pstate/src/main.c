#define _GNU_SOURCE
#include "test_framework.h"

#include <signal.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>

#define SIGNAL_ENTRY_NZCV UINT64_C(0x60000000)
#define SIGNAL_RETURN_NZCV UINT64_C(0x90000000)
#define SIGNAL_MODE_DAIF_NZCV UINT64_C(0xf00003df)
static volatile sig_atomic_t signal_pstate_matches;

static void signal_pstate_handler(int signo, siginfo_t *info, void *opaque)
{
    (void)signo;
    (void)info;
    ucontext_t *ctx = opaque;
    uint64_t pstate = ctx->uc_mcontext.pstate;

    signal_pstate_matches =
        (pstate & SIGNAL_MODE_DAIF_NZCV) == SIGNAL_ENTRY_NZCV;
    ctx->uc_mcontext.pstate = SIGNAL_RETURN_NZCV;
}

static void check_signal_pstate(pid_t pid, pid_t tid)
{
    struct sigaction action = {0};
    uint64_t observed;
    long result;

    action.sa_sigaction = signal_pstate_handler;
    action.sa_flags = SA_SIGINFO;
    sigemptyset(&action.sa_mask);
    int installed = sigaction(SIGUSR1, &action, NULL);
    CHECK(installed == 0, "install PSTATE round-trip signal handler");
    if (installed != 0) {
        return;
    }

    sigset_t unblock;
    sigemptyset(&unblock);
    sigaddset(&unblock, SIGUSR1);
    int unblocked = sigprocmask(SIG_UNBLOCK, &unblock, NULL);
    CHECK(unblocked == 0, "unblock PSTATE round-trip signal");
    if (unblocked != 0) {
        return;
    }
    __asm__ volatile("mov x0, %[pid]\n\t"
                     "mov x1, %[tid]\n\t"
                     "mov x2, %[signo]\n\t"
                     "mov x8, %[tgkill]\n\t"
                     "msr nzcv, %[entry]\n\t"
                     "svc #0\n\t"
                     "mrs %[out], nzcv\n\t"
                     "mov %[ret], x0"
                     : [out] "=r"(observed), [ret] "=r"(result)
                     : [pid] "r"((long)pid), [tid] "r"((long)tid),
                       [signo] "r"((long)SIGUSR1),
                       [tgkill] "r"((long)SYS_tgkill),
                       [entry] "r"(SIGNAL_ENTRY_NZCV)
                     : "x0", "x1", "x2", "x8", "cc", "memory");

    CHECK(result == 0 && signal_pstate_matches,
          "signal frame exports native EL0 PSTATE with DAIF clear and live NZCV");
    CHECK(observed == SIGNAL_RETURN_NZCV,
          "rt_sigreturn restores the handler's legal NZCV");
}

int main(void)
{
    TEST_START("AArch64 signal PSTATE round trip");
    check_signal_pstate(getpid(), gettid());
    TEST_DONE();
}
