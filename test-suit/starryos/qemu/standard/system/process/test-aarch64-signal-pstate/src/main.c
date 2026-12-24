#define _GNU_SOURCE
#include "test_framework.h"

#include <signal.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>

#define SIGNAL_ENTRY_NZCV UINT64_C(0x60000000)
#define SIGNAL_RETURN_NZCV UINT64_C(0x90000000)
#define SIGNAL_MODE_DAIF_NZCV UINT64_C(0xf00003df)
#define PSTATE_MODE_EL1H 0x5
#define PSTATE_IRQ_MASK (1 << 7)

static volatile sig_atomic_t signal_pstate_matches;
static volatile sig_atomic_t invalid_bits;
static volatile sig_atomic_t marker_fd;
/* Set by the resume-path handlers inside the child; the child refuses to
 * exit0 unless the handler truly ran, so a lost delivery cannot pass. */
static volatile sig_atomic_t resume_handler_ran;

static void signal_pstate_handler(int signo, siginfo_t *info, void *opaque)
{
    (void)signo;
    (void)info;
    ucontext_t *ctx = opaque;
    uint64_t pstate = ctx->uc_mcontext.pstate;

    signal_pstate_matches =
        (pstate & SIGNAL_MODE_DAIF_NZCV) == SIGNAL_ENTRY_NZCV;
    ctx->uc_mcontext.pstate = SIGNAL_RETURN_NZCV | invalid_bits;
    /* A fault before the handler edits the frame is not a rejection. */
    if (invalid_bits != 0 && write(marker_fd, "!", 1) != 1) {
        _exit(1);
    }
}

static void check_invalid_pstate(sig_atomic_t bits, const char *description)
{
    int marker[2];
    if (pipe(marker) != 0) {
        CHECK(0, "create PSTATE handler marker pipe");
        return;
    }

    pid_t child = fork();
    if (child == 0) {
        close(marker[0]);
        marker_fd = marker[1];
        invalid_bits = bits;
        if (syscall(SYS_tgkill, getpid(), gettid(), SIGUSR1) != 0) {
            _exit(2);
        }
        _exit(42); /* Unexpectedly resumed after rt_sigreturn. */
    }
    close(marker[1]);
    if (child < 0) {
        close(marker[0]);
        CHECK(0, "fork a child for invalid PSTATE");
        return;
    }

    int status = 0;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    char byte;
    int edited = waited == child && read(marker[0], &byte, 1) == 1 && byte == '!';
    close(marker[0]);
    char message[192];
    snprintf(message, sizeof(message), "%s (edited=%d, wait status=0x%x)",
             description, edited, waited == child ? (unsigned int)status : ~0u);
    CHECK(edited && WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV, message);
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

    /* Children inherit the same handler and unblocked SIGUSR1. */
    check_invalid_pstate(PSTATE_MODE_EL1H, "rt_sigreturn rejects EL1h with SIGSEGV");
    check_invalid_pstate(PSTATE_IRQ_MASK, "rt_sigreturn rejects DAIF.I with SIGSEGV");
}

/* An untouched frame must resume normally, and a frame whose RES0 pstate bits
 * are set must resume with those bits cleared — neither may die. */
static void legal_state_handler(int signo, siginfo_t *info, void *opaque)
{
    (void)signo;
    (void)info;
    (void)opaque;
    resume_handler_ran = 1;
}

static void res0_state_handler(int signo, siginfo_t *info, void *opaque)
{
    (void)signo;
    (void)info;
    ucontext_t *ctx = opaque;
    resume_handler_ran = 1;
    /* Bit20 sits inside the architecturally reserved SPSR range 20:13; only a
     * kernel that clears RES0 bits before `eret` can resume the child. */
    ctx->uc_mcontext.pstate |= UINT64_C(1) << 20;
}

static void check_resume_child(void (*handler)(int, siginfo_t *, void *),
                               const char *description)
{
    char message[192];
    pid_t child = fork();
    if (child < 0) {
        CHECK(0, "fork for resume-child check");
        return;
    }
    if (child == 0) {
        struct sigaction action = {0};
        action.sa_sigaction = handler;
        action.sa_flags = SA_SIGINFO;
        sigemptyset(&action.sa_mask);
        if (sigaction(SIGUSR1, &action, NULL) != 0)
            _exit(2);
        resume_handler_ran = 0;
        if (syscall(SYS_tgkill, getpid(), gettid(), SIGUSR1) != 0)
            _exit(3);
        /* A lost or undelivered signal must not look like a pass: only a
         * child whose handler actually ran may exit0. */
        if (!resume_handler_ran)
            _exit(4);
        _exit(0); /* rt_sigreturn resumed the interrupted code. */
    }
    int status = 0;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    snprintf(message, sizeof(message), "%s (wait status=0x%x)", description,
             waited == child ? (unsigned int)status : ~0u);
    CHECK(waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          message);
}

int main(void)
{
    TEST_START("AArch64 signal PSTATE round trip");
    check_signal_pstate(getpid(), gettid());
    check_resume_child(legal_state_handler,
                       "untampered sigreturn frame resumes normally");
    check_resume_child(res0_state_handler,
                       "RES0-tampered pstate cleared, child resumes safely");
    TEST_DONE();
}
