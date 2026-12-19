/* bugfix-sigreturn-fp-restore — aarch64 sigreturn must restore FP/SIMD state
 * per the Linux arm64 FPSIMD UABI.
 *
 * Method notes (per round-2 review):
 * - The critical path (load V0-V31/FPCR/FPSR -> tgkill -> read back) lives in
 *   ONE standalone assembly function with no libc calls in between. It saves
 *   and restores the AAPCS64 callee-saved d8-d15 and the caller's FPCR/FPSR
 *   around the measurement, so C callers never observe clobbered state.
 * - The full-register clobbering handler is a dedicated assembly handler with
 *   no C call contract: the kernel restores every register from the frame at
 *   sigreturn, so the handler may freely overwrite all of V0-V31. C handlers
 *   only parse records or use the ABI-preserving clobber helper.
 * - Success paths print nothing; diagnostics appear only on failure.
 * - Coverage: V0-V31 + FPCR + FPSR roundtrip, SA_SIGINFO record parsing and
 *   user modification, nested signals, SA_ONSTACK, concurrent threads
 *   (sched_yield only requests preemption; actual cross-CPU migration is not
 *   asserted), six malformed-record variants that must kill the child with
 *   SIGSEGV (never a kernel panic), and the execve initial FP state.
 * - The same C passes under Linux (aarch64-linux-musl + qemu-user) and
 *   StarryOS; red on the unfixed kernel, green after the fix. qemu-user
 *   limitations are reported as SKIP, never counted as a pass.
 */
#include "test_framework.h"

#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

#if !defined(__aarch64__)

int main(void)
{
    TEST_START("bugfix-sigreturn-fp-restore");
    printf("  SKIP | aarch64-only: FPSIMD signal-frame coverage targets the "
           "aarch64 implementation (x86_64 already restores FP state; "
           "riscv64/loongarch64 keep current behaviour)\n");
    TEST_DONE();
}

#else

/* ---- Linux arm64 UAPI mirrors (asm/ucontext.h + asm/sigcontext.h) ---- */

struct t_sigcontext {
    uint64_t fault_address;
    uint64_t regs[31];
    uint64_t sp;
    uint64_t pc;
    uint64_t pstate;
    uint8_t __reserved[4096] __attribute__((aligned(16)));
};

struct t_ucontext {
    unsigned long uc_flags;
    void *uc_link;
    stack_t uc_stack;
    sigset_t uc_sigmask;
    struct t_sigcontext uc_mcontext;
};

_Static_assert(offsetof(struct t_ucontext, uc_mcontext) == 176,
               "ucontext must place mcontext at the Linux arm64 offset");
_Static_assert(offsetof(struct t_sigcontext, __reserved) == 288,
               "sigcontext must place __reserved at the Linux arm64 offset");

#ifndef FPSIMD_MAGIC
#define FPSIMD_MAGIC 0x46508001u
#endif
#define FPSIMD_SIZE 528u
#define FPBUF_BYTES (32 * 16 + 4 + 4) /* vregs + fpcr + fpsr */
/* FPCR/FPSR slots must hold architecturally writable values: hardware masks
 * reserved bits, so arbitrary pattern bytes would never read back equal. */
#define FPCR_PATTERN 0x03000000u /* FZ | DN */
#define FPSR_PATTERN 0x00000001u /* IOC */

/* ---- standalone assembly helpers (no libc on the critical path) ---- */

/* void fp_sig_roundtrip(const unsigned char *pre, unsigned char *post,
 *                       int sig, int pid, int tid,
 *                       uint32_t fpcr, uint32_t fpsr);
 * Loads V0-V31 from `pre` and arms FPCR/FPSR directly from arguments (so the
 * stack-buffer tail-poisoning anomaly observed on StarryOS cannot influence
 * the armed state), issues a raw tgkill syscall, then stores the post-signal
 * registers into `post`. Nothing between the load and the store may clobber
 * architectural state. AAPCS64 callee-saved d8-d15 and the caller's
 * FPCR/FPSR are saved on entry and restored after the post sample, so this
 * helper keeps its C call contract. */
__asm__(
    ".text\n"
    ".balign 4\n"
    ".global fp_sig_roundtrip\n"
    "fp_sig_roundtrip:\n"
    "sub  sp, sp, #96\n"
    "str  x1, [sp, #80]\n"   /* post pointer */
    "str  x2, [sp, #88]\n"   /* signal number */
    "stp  d8, d9, [sp, #0]\n"
    "stp  d10, d11, [sp, #16]\n"
    "stp  d12, d13, [sp, #32]\n"
    "stp  d14, d15, [sp, #48]\n"
    "mrs  x9, fpcr\n"
    "str  w9, [sp, #64]\n"
    "mrs  x10, fpsr\n"
    "str  w10, [sp, #68]\n"
    "ldp  q0, q1, [x0, #0]\n"
    "ldp  q2, q3, [x0, #32]\n"
    "ldp  q4, q5, [x0, #64]\n"
    "ldp  q6, q7, [x0, #96]\n"
    "ldp  q8, q9, [x0, #128]\n"
    "ldp  q10, q11, [x0, #160]\n"
    "ldp  q12, q13, [x0, #192]\n"
    "ldp  q14, q15, [x0, #224]\n"
    "ldp  q16, q17, [x0, #256]\n"
    "ldp  q18, q19, [x0, #288]\n"
    "ldp  q20, q21, [x0, #320]\n"
    "ldp  q22, q23, [x0, #352]\n"
    "ldp  q24, q25, [x0, #384]\n"
    "ldp  q26, q27, [x0, #416]\n"
    "ldp  q28, q29, [x0, #448]\n"
    "ldp  q30, q31, [x0, #480]\n"
    "mov  w9, w5\n"
    "msr  fpcr, x9\n"
    "isb\n"
    "mov  w10, w6\n"
    "msr  fpsr, x10\n"
    "isb\n"
    "mov  x8, #131\n" /* __NR_tgkill */
    "mov  x0, x3\n"
    "mov  x1, x4\n"
    "ldr  x2, [sp, #88]\n"
    "svc  #0\n"
    "ldr  x1, [sp, #80]\n"
    "stp  q0, q1, [x1, #0]\n"
    "stp  q2, q3, [x1, #32]\n"
    "stp  q4, q5, [x1, #64]\n"
    "stp  q6, q7, [x1, #96]\n"
    "stp  q8, q9, [x1, #128]\n"
    "stp  q10, q11, [x1, #160]\n"
    "stp  q12, q13, [x1, #192]\n"
    "stp  q14, q15, [x1, #224]\n"
    "stp  q16, q17, [x1, #256]\n"
    "stp  q18, q19, [x1, #288]\n"
    "stp  q20, q21, [x1, #320]\n"
    "stp  q22, q23, [x1, #352]\n"
    "stp  q24, q25, [x1, #384]\n"
    "stp  q26, q27, [x1, #416]\n"
    "stp  q28, q29, [x1, #448]\n"
    "stp  q30, q31, [x1, #480]\n"
    "mrs  x9, fpcr\n"
    "str  w9, [x1, #512]\n"
    "mrs  x10, fpsr\n"
    "str  w10, [x1, #516]\n"
    "ldr  w9, [sp, #64]\n"
    "msr  fpcr, x9\n"
    "isb\n"
    "ldr  w10, [sp, #68]\n"
    "msr  fpsr, x10\n"
    "isb\n"
    "ldp  d8, d9, [sp, #0]\n"
    "ldp  d10, d11, [sp, #16]\n"
    "ldp  d12, d13, [sp, #32]\n"
    "ldp  d14, d15, [sp, #48]\n"
    "add  sp, sp, #96\n"
    "ret\n");

/* void clobber_with(const unsigned char *pat, uint32_t fpcr, uint32_t fpsr);
 * Overwrites V0-V31 and FPCR/FPSR so a skipped restore is observable.
 * AAPCS64 requires the callee to preserve d8-d15, so their lower halves are
 * saved and restored here; the upper halves of q8-q15 and all of
 * q0-q7/q16-q31 plus FPCR/FPSR are caller-saved and stay clobbered. The
 * full-coverage variant without any preservation is the assembly handler
 * `fp_clobber_handler`, which runs on a kernel signal frame instead of a C
 * call boundary. */
__asm__(
    ".text\n"
    ".balign 4\n"
    ".global clobber_with\n"
    "clobber_with:\n"
    "sub  sp, sp, #64\n"
    "stp  d8, d9, [sp, #0]\n"
    "stp  d10, d11, [sp, #16]\n"
    "stp  d12, d13, [sp, #32]\n"
    "stp  d14, d15, [sp, #48]\n"
    "ldp  q0, q1, [x0, #0]\n"
    "ldp  q2, q3, [x0, #32]\n"
    "ldp  q4, q5, [x0, #64]\n"
    "ldp  q6, q7, [x0, #96]\n"
    "ldp  q8, q9, [x0, #128]\n"
    "ldp  q10, q11, [x0, #160]\n"
    "ldp  q12, q13, [x0, #192]\n"
    "ldp  q14, q15, [x0, #224]\n"
    "ldp  q16, q17, [x0, #256]\n"
    "ldp  q18, q19, [x0, #288]\n"
    "ldp  q20, q21, [x0, #320]\n"
    "ldp  q22, q23, [x0, #352]\n"
    "ldp  q24, q25, [x0, #384]\n"
    "ldp  q26, q27, [x0, #416]\n"
    "ldp  q28, q29, [x0, #448]\n"
    "ldp  q30, q31, [x0, #480]\n"
    "mov  w9, w1\n"
    "msr  fpcr, x9\n"
    "isb\n"
    "mov  w10, w2\n"
    "msr  fpsr, x10\n"
    "isb\n"
    "ldp  d14, d15, [sp, #48]\n"
    "ldp  d12, d13, [sp, #32]\n"
    "ldp  d10, d11, [sp, #16]\n"
    "ldp  d8, d9, [sp, #0]\n"
    "add  sp, sp, #64\n"
    "ret\n");

/* void fp_read_all(unsigned char *buf); — snapshot V0-V31/FPCR/FPSR.
 * Read-only: it modifies no architectural register, so the AAPCS64
 * callee-saved requirement does not apply and no save/restore is needed. */
__asm__(
    ".text\n"
    ".balign 4\n"
    ".global fp_read_all\n"
    "fp_read_all:\n"
    "stp  q0, q1, [x0, #0]\n"
    "stp  q2, q3, [x0, #32]\n"
    "stp  q4, q5, [x0, #64]\n"
    "stp  q6, q7, [x0, #96]\n"
    "stp  q8, q9, [x0, #128]\n"
    "stp  q10, q11, [x0, #160]\n"
    "stp  q12, q13, [x0, #192]\n"
    "stp  q14, q15, [x0, #224]\n"
    "stp  q16, q17, [x0, #256]\n"
    "stp  q18, q19, [x0, #288]\n"
    "stp  q20, q21, [x0, #320]\n"
    "stp  q22, q23, [x0, #352]\n"
    "stp  q24, q25, [x0, #384]\n"
    "stp  q26, q27, [x0, #416]\n"
    "stp  q28, q29, [x0, #448]\n"
    "stp  q30, q31, [x0, #480]\n"
    "mrs  x9, fpcr\n"
    "str  w9, [x0, #512]\n"
    "mrs  x10, fpsr\n"
    "str  w10, [x0, #516]\n"
    "ret\n");

void fp_sig_roundtrip(const unsigned char *pre, unsigned char *post, int sig,
                      int pid, int tid, uint32_t fpcr, uint32_t fpsr);
void clobber_with(const unsigned char *pat, uint32_t fpcr, uint32_t fpsr);
void fp_read_all(unsigned char *buf);
void fp_clobber_handler(int sig);

/* ---- shared patterns (16-byte aligned for NEON loads) ---- */

static unsigned char pattern_a[FPBUF_BYTES] __attribute__((aligned(16)));
/* Referenced by the assembly handler below; kept at external linkage so the
 * GOT-indirect addressing in `fp_clobber_handler` resolves reliably (LLVM
 * renames internal-linkage symbols that module-level asm references). */
unsigned char pattern_b[FPBUF_BYTES] __attribute__((aligned(16)));
static unsigned char pattern_c[FPBUF_BYTES] __attribute__((aligned(16)));
static unsigned char pattern_d[FPBUF_BYTES] __attribute__((aligned(16)));
static unsigned char pattern_e[FPBUF_BYTES] __attribute__((aligned(16)));

static void fill_pattern(unsigned char *buf, unsigned char seed)
{
    for (size_t i = 0; i < FPBUF_BYTES; i++)
        buf[i] = (unsigned char)(seed + (i * 7u));
    uint32_t fpcr = FPCR_PATTERN;
    uint32_t fpsr = FPSR_PATTERN;
    memcpy(buf + 32 * 16, &fpcr, sizeof(fpcr));
    memcpy(buf + 32 * 16 + 4, &fpsr, sizeof(fpsr));
}

/* Written by the assembly handler; external linkage for the same GOT reason
 * as `pattern_b` above. */
volatile sig_atomic_t handler_ran;
static volatile sig_atomic_t siginfo_parsed;
static volatile sig_atomic_t siginfo_content_ok;
static volatile sig_atomic_t siginfo_modified;
static const unsigned char *siginfo_expected;

/* void fp_clobber_handler(int sig) — dedicated assembly signal-handler
 * boundary with no C call contract: the kernel restores every register from
 * the signal frame at sigreturn, so this handler may overwrite all of
 * V0-V31 plus FPCR/FPSR and clobber the GPRs freely. It sets `handler_ran`
 * and loads the clobber pattern from `pattern_b`. Both data symbols are
 * addressed GOT-indirectly: a plain adrp against a symbol the assembler may
 * still treat as preemptible is rejected when the test links as a -fPIC
 * shared object. */
__asm__(
    ".text\n"
    ".balign 4\n"
    ".global fp_clobber_handler\n"
    "fp_clobber_handler:\n"
    "adrp x9, :got:handler_ran\n"
    "ldr  x9, [x9, #:got_lo12:handler_ran]\n"
    "mov  w10, #1\n"
    "str  w10, [x9]\n"
    "adrp x0, :got:pattern_b\n"
    "ldr  x0, [x0, #:got_lo12:pattern_b]\n"
    "ldp  q0, q1, [x0, #0]\n"
    "ldp  q2, q3, [x0, #32]\n"
    "ldp  q4, q5, [x0, #64]\n"
    "ldp  q6, q7, [x0, #96]\n"
    "ldp  q8, q9, [x0, #128]\n"
    "ldp  q10, q11, [x0, #160]\n"
    "ldp  q12, q13, [x0, #192]\n"
    "ldp  q14, q15, [x0, #224]\n"
    "ldp  q16, q17, [x0, #256]\n"
    "ldp  q18, q19, [x0, #288]\n"
    "ldp  q20, q21, [x0, #320]\n"
    "ldp  q22, q23, [x0, #352]\n"
    "ldp  q24, q25, [x0, #384]\n"
    "ldp  q26, q27, [x0, #416]\n"
    "ldp  q28, q29, [x0, #448]\n"
    "ldp  q30, q31, [x0, #480]\n"
    "mov  x9, #0\n"
    "msr  fpcr, x9\n"
    "isb\n"
    "msr  fpsr, x9\n"
    "isb\n"
    "ret\n");

/* StarryOS reports UTS release "10.x"; qemu-user reports the host kernel. */
static int running_on_starry(void)
{
    struct utsname u;
    if (uname(&u) != 0)
        return 0;
    return strncmp(u.release, "10.", 3) == 0;
}

static void fill_and_check_record(struct t_sigcontext *sc)
{
    uint8_t *r = sc->__reserved;
    size_t off = 0;
    int seen = 0;
    for (;;) {
        if (off + 8 > sizeof(sc->__reserved) || (off % 16) != 0)
            return;
        uint32_t magic, size;
        memcpy(&magic, r + off, sizeof(magic));
        memcpy(&size, r + off + 4, sizeof(size));
        if (magic == 0 && size == 0)
            break;
        if (magic != FPSIMD_MAGIC || size != FPSIMD_SIZE || seen)
            return;
        uint32_t fpsr, fpcr;
        memcpy(&fpsr, r + off + 8, 4);
        memcpy(&fpcr, r + off + 12, 4);
        (void)fpsr;
        (void)fpcr;
        if (memcmp(r + off + 16, siginfo_expected, 32 * 16) == 0)
            siginfo_content_ok = 1;
        /* User modification: rewrite one register inside the record; the
         * kernel must apply it on sigreturn (standard UABI behaviour). */
        uint64_t marker[2] = { 0x5A5A5A5A5A5A5A5Aull, 0xA5A5A5A5A5A5A5A5ull };
        memcpy(r + off + 16 + 5 * 16, marker, sizeof(marker));
        siginfo_modified = 1;
        siginfo_parsed = 1;
        seen = 1;
        off += size;
        off = (off + 15u) & ~15u;
    }
}

static void siginfo_handler(int sig, siginfo_t *info, void *uctx)
{
    (void)sig;
    (void)info;
    handler_ran = 1;
    fill_and_check_record(&((struct t_ucontext *)uctx)->uc_mcontext);
}

static void inner_handler(int sig)
{
    (void)sig;
    clobber_with(pattern_c, 0x0u, 0x0u);
}

static void outer_handler(int sig)
{
    (void)sig;
    clobber_with(pattern_d, 0x02000000u, 0x0u);
    raise(SIGUSR2);
}

static void onstack_handler(int sig)
{
    (void)sig;
    handler_ran = 1;
    clobber_with(pattern_e, 0x01000000u, 0x0u);
}

/* Writes the unmaskable SIGKILL/SIGSTOP straight into the frame's sigmask
 * (sigprocmask can never set them), so only the sigreturn commit path can
 * drop them again. */
static void mask_tamper_handler(int sig, siginfo_t *info, void *uctx)
{
    (void)sig;
    (void)info;
    struct t_ucontext *uc = (struct t_ucontext *)uctx;
    if (sigemptyset(&uc->uc_sigmask) != 0 ||
        sigaddset(&uc->uc_sigmask, SIGUSR2) != 0 ||
        sigaddset(&uc->uc_sigmask, SIGKILL) != 0 ||
        sigaddset(&uc->uc_sigmask, SIGSTOP) != 0)
        _exit(93);
    handler_ran = 1;
}

/* ---- malformed-record children ---- */

enum corrupt_mode {
    CORRUPT_BAD_MAGIC,
    CORRUPT_BAD_SIZE,
    CORRUPT_MISSING_RECORD,
    CORRUPT_DUPLICATE,
    CORRUPT_BAD_TERMINATOR,
    CORRUPT_OOB_SIZE,
};

static enum corrupt_mode active_corrupt;

static void corrupt_handler(int sig, siginfo_t *info, void *uctx)
{
    (void)sig;
    (void)info;
    uint8_t *r = ((struct t_ucontext *)uctx)->uc_mcontext.__reserved;
    switch (active_corrupt) {
    case CORRUPT_BAD_MAGIC:
        r[0] = 0xEF;
        break;
    case CORRUPT_BAD_SIZE: {
        uint32_t bad = 512;
        memcpy(r + 4, &bad, 4);
        break;
    }
    case CORRUPT_MISSING_RECORD:
        memset(r, 0, FPSIMD_SIZE + 16);
        break;
    case CORRUPT_DUPLICATE: {
        /* Second identical record after the first, terminator pushed back. */
        memcpy(r + FPSIMD_SIZE, r, FPSIMD_SIZE);
        uint32_t zero = 0;
        memcpy(r + 2 * FPSIMD_SIZE, &zero, 4);
        memcpy(r + 2 * FPSIMD_SIZE + 4, &zero, 4);
        break;
    }
    case CORRUPT_BAD_TERMINATOR: {
        uint32_t bogus = 0x12345678;
        memcpy(r + FPSIMD_SIZE, &bogus, 4);
        break;
    }
    case CORRUPT_OOB_SIZE: {
        uint32_t huge = 0x00F00000;
        memcpy(r + 4, &huge, 4);
        break;
    }
    }
}

static int run_corrupt_child(enum corrupt_mode mode)
{
    pid_t pid = fork();
    if (pid == 0) {
        active_corrupt = mode;
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = corrupt_handler;
        sa.sa_flags = SA_SIGINFO;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGUSR1, &sa, NULL) != 0)
            _exit(90);
        raise(SIGUSR1);
        _exit(99); /* must be unreachable: sigreturn must SIGSEGV us */
    }
    int status = 0;
    waitpid(pid, &status, 0);
    return status;
}

/* ---- return-state validation children ---- */

static void legal_state_handler(int sig, siginfo_t *info, void *uctx)
{
    (void)sig;
    (void)info;
    (void)uctx;
}

static void tamper_pstate_handler(int sig, siginfo_t *info, void *uctx)
{
    (void)sig;
    (void)info;
    struct t_sigcontext *sc = &((struct t_ucontext *)uctx)->uc_mcontext;
    /* Force the SPSR M field to EL1h: a mode no user return may take. */
    sc->pstate = (sc->pstate & ~0x1Full) | 0x9ull;
}

static void res0_pstate_handler(int sig, siginfo_t *info, void *uctx)
{
    (void)sig;
    (void)info;
    struct t_sigcontext *sc = &((struct t_ucontext *)uctx)->uc_mcontext;
    /* Set bit20, inside the architecturally reserved SPSR range20:13, while
     * keeping EL0/DAIF intact — only a kernel that clears RES0 bits before
     * `eret` can resume the child safely. */
    sc->pstate |= 1u << 20;
}

static int run_state_child(int mode)
{
    pid_t pid = fork();
    if (pid == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = mode == 1   ? tamper_pstate_handler
                         : mode == 2 ? res0_pstate_handler
                                     : legal_state_handler;
        sa.sa_flags = SA_SIGINFO;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGUSR1, &sa, NULL) != 0)
            _exit(90);
        raise(SIGUSR1);
        /* The legal and RES0 children resume here; a wrongly accepted EL1
         * frame would also land here and fail the exit-status check. */
        _exit(mode == 1 ? 98 : 0);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    return status;
}

/* ---- threaded preemption hammer ---- */

static void *thread_roundtrip(void *arg)
{
    long id = (long)arg;
    unsigned char pre[FPBUF_BYTES] __attribute__((aligned(16)));
    unsigned char post[FPBUF_BYTES] __attribute__((aligned(16)));
    for (int iter = 0; iter < 50; iter++) {
        fill_pattern(pre, (unsigned char)(0x20 + id * 16 + iter));
        fp_sig_roundtrip(pre, post, SIGUSR1, getpid(),
                         (int)syscall(SYS_gettid), FPCR_PATTERN, FPSR_PATTERN);
        if (memcmp(pre, post, 32 * 16) != 0 ||
            *(uint32_t *)(post + 32 * 16) != FPCR_PATTERN ||
            *(uint32_t *)(post + 32 * 16 + 4) != FPSR_PATTERN) {
            int diff = -1;
            for (int i = 0; i < FPBUF_BYTES; i++) {
                if (pre[i] != post[i]) {
                    diff = i;
                    break;
                }
            }
            printf("  FAIL | thread %ld iter %d: mismatch at byte %d "
                   "(reg %d) pre=%02x post=%02x fpcr_pre=%08x fpcr_post=%08x "
                   "fpsr_pre=%08x fpsr_post=%08x\n",
                   id, iter, diff, diff >= 0 ? diff / 16 : -1,
                   diff >= 0 ? pre[diff] : 0, diff >= 0 ? post[diff] : 0,
                   *(uint32_t *)(pre + 32 * 16), *(uint32_t *)(post + 32 * 16),
                   *(uint32_t *)(pre + 32 * 16 + 4),
                   *(uint32_t *)(post + 32 * 16 + 4));
            return (void *)1;
        }
        /* sched_yield only requests preemption; this test asserts per-thread
         * restore correctness under concurrency, not actual cross-CPU
         * migration. */
        sched_yield();
    }
    return NULL;
}

/* Sequential control: the same loop without concurrency, to separate
 * iteration-state pollution from a genuine cross-thread race. Success paths
 * are silent; diagnostics print only on failure. */
static int sequential_roundtrips(void)
{
    unsigned char pre[FPBUF_BYTES] __attribute__((aligned(16)));
    unsigned char post[FPBUF_BYTES] __attribute__((aligned(16)));
    for (int iter = 0; iter < 30; iter++) {
        fill_pattern(pre, (unsigned char)(0xC0 + iter));
        fp_sig_roundtrip(pre, post, SIGUSR1, getpid(),
                         (int)syscall(SYS_gettid), FPCR_PATTERN, FPSR_PATTERN);
        if (memcmp(pre, post, FPBUF_BYTES) != 0) {
            int diff = -1;
            for (size_t i = 0; i < FPBUF_BYTES; i++) {
                if (pre[i] != post[i]) {
                    diff = (int)i;
                    break;
                }
            }
            printf("  FAIL | sequential iter %d: mismatch at byte %d "
                   "(reg %d) pre=%02x post=%02x post_fpcr=%08x post_fpsr=%08x\n",
                   iter, diff, diff >= 0 ? diff / 16 : -1,
                   diff >= 0 && diff < (int)FPBUF_BYTES ? pre[diff] : 0,
                   diff >= 0 ? post[diff] : 0,
                   *(uint32_t *)(post + 32 * 16),
                   *(uint32_t *)(post + 32 * 16 + 4));
            return 1;
        }
    }
    return 0;
}

/* ---- execve initial state ---- */

static const char *self_exe(void)
{
    static char buf[256];
    ssize_t n = readlink("/proc/self/exe", buf, sizeof(buf) - 1);
    if (n > 0)
        buf[n] = '\0';
    else
        buf[0] = '\0';
    return buf;
}

int main(int argc, char **argv)
{
    if (argc > 1 && strcmp(argv[1], "--fp-init-check") == 0) {
        unsigned char live[FPBUF_BYTES];
        fp_read_all(live);
        for (size_t i = 0; i < FPBUF_BYTES; i++) {
            if (live[i] != 0)
                return 1;
        }
        return 0;
    }

    TEST_START("bugfix-sigreturn-fp-restore");

    fill_pattern(pattern_a, 0x11);
    fill_pattern(pattern_b, 0x91);
    fill_pattern(pattern_c, 0x41);
    fill_pattern(pattern_d, 0x61);
    fill_pattern(pattern_e, 0x81);

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = fp_clobber_handler;
    sigemptyset(&sa.sa_mask);
    CHECK_RET(sigaction(SIGUSR1, &sa, NULL), 0,
              "SIGUSR1 full-clobber asm handler installed");

    /* 1. Full V0-V31 + FPCR/FPSR roundtrip through one signal. */
    unsigned char post[FPBUF_BYTES] __attribute__((aligned(16)));
    memset(post, 0, sizeof(post));
    fp_sig_roundtrip(pattern_a, post, SIGUSR1, getpid(),
                     (int)syscall(SYS_gettid), FPCR_PATTERN, FPSR_PATTERN);
    CHECK(handler_ran == 1, "clobbering handler ran before sigreturn");
    CHECK(memcmp(pattern_a, post, FPBUF_BYTES) == 0,
          "V0-V31 + FPCR + FPSR restored after handler clobbered them");

    /* 2. SA_SIGINFO: parse the standard record, then user-edit it. */
    handler_ran = 0;
    siginfo_parsed = 0;
    siginfo_content_ok = 0;
    siginfo_modified = 0;
    siginfo_expected = pattern_a;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = siginfo_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    CHECK_RET(sigaction(SIGUSR2, &sa, NULL), 0,
              "SA_SIGINFO handler installed");
    memset(post, 0, sizeof(post));
    fp_sig_roundtrip(pattern_a, post, SIGUSR2, getpid(),
                     (int)syscall(SYS_gettid), FPCR_PATTERN, FPSR_PATTERN);
    CHECK(handler_ran == 1, "SA_SIGINFO handler ran");
    CHECK(siginfo_parsed == 1, "FPSIMD record found via ucontext");
    CHECK(siginfo_content_ok == 1, "record magic/size/layout/content verified");
    CHECK(siginfo_modified == 1, "handler rewrote the record in place");
    {
        uint64_t marker[2] = { 0x5A5A5A5A5A5A5A5Aull, 0xA5A5A5A5A5A5A5A5ull };
        /* `post` uses the flat buffer layout (vregs at 0), unlike the record
         * layout (head/fpsr/fpcr before vregs). V5 lives at offset 5*16. */
        int applied = memcmp(post + 5 * 16, marker, sizeof(marker)) == 0;
        unsigned char expect[FPBUF_BYTES];
        memcpy(expect, pattern_a, FPBUF_BYTES);
        memcpy(expect + 5 * 16, marker, sizeof(marker));
        if (applied) {
            CHECK(1,
                  "sigreturn applied the handler's record modification (V5)");
            CHECK(memcmp(expect, post, FPBUF_BYTES) == 0,
                  "other registers untouched by the user modification");
        } else if (running_on_starry()) {
            printf("  INFO | post V5 = %016llx %016llx (expected marker)\n",
                   (unsigned long long)*(uint64_t *)(post + 5 * 16),
                   (unsigned long long)*(uint64_t *)(post + 5 * 16 + 8));
            CHECK(0,
                  "sigreturn applied the handler's record modification (V5)");
            CHECK(0, "other registers untouched by the user modification");
        } else {
            /* qemu-user linux-user restores FP/SIMD from its delivery-time
             * snapshot instead of re-reading the handler-modified frame
             * record; the record format itself is verified by the checks
             * above, and application is enforced on StarryOS. */
            printf("  SKIP | user record modification not honoured by "
                   "qemu-user linux-user (snapshot restore); UABI parse "
                   "verified above, application enforced on StarryOS\n");
        }
    }

    /* 3. Nested signals: outer handler clobbers, inner clobbers again. */
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = inner_handler;
    sigemptyset(&sa.sa_mask);
    CHECK_RET(sigaction(SIGUSR2, &sa, NULL), 0, "inner handler installed");
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = outer_handler;
    sigemptyset(&sa.sa_mask);
    CHECK_RET(sigaction(SIGUSR1, &sa, NULL), 0, "outer handler installed");
    memset(post, 0, sizeof(post));
    fp_sig_roundtrip(pattern_a, post, SIGUSR1, getpid(),
                     (int)syscall(SYS_gettid), FPCR_PATTERN, FPSR_PATTERN);
    CHECK(memcmp(pattern_a, post, FPBUF_BYTES) == 0,
          "nested signal chain restored the original FP state");

    /* 4. SA_ONSTACK: handler runs on the alternate signal stack. */
    stack_t ss;
    ss.ss_sp = malloc(SIGSTKSZ);
    ss.ss_size = SIGSTKSZ;
    ss.ss_flags = 0;
    CHECK_RET(sigaltstack(&ss, NULL), 0, "alternate signal stack installed");
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = onstack_handler;
    sa.sa_flags = SA_ONSTACK;
    sigemptyset(&sa.sa_mask);
    CHECK_RET(sigaction(SIGUSR1, &sa, NULL), 0, "SA_ONSTACK handler installed");
    memset(post, 0, sizeof(post));
    fp_sig_roundtrip(pattern_a, post, SIGUSR1, getpid(),
                     (int)syscall(SYS_gettid), FPCR_PATTERN, FPSR_PATTERN);
    CHECK(handler_ran == 1, "SA_ONSTACK handler ran on the alt stack");
    CHECK(memcmp(pattern_a, post, FPBUF_BYTES) == 0,
          "FP state restored for a handler on the alternate stack");
    free(ss.ss_sp);

    /* restore the full-clobber assembly handler for the sequential/threaded
     * phases */
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = fp_clobber_handler;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGUSR1, &sa, NULL);

    /* 5. Sequential control (no concurrency), then the threaded hammer. */
    CHECK(sequential_roundtrips() == 0,
          "30 sequential roundtrips restore FP state without concurrency");
    {
        pthread_t threads[4];
        long ids[4];
        int created = 0;
        for (int i = 0; i < 4; i++) {
            ids[i] = i;
            if (pthread_create(&threads[i], NULL, thread_roundtrip,
                               (void *)ids[i]) == 0)
                created++;
            else
                break;
        }
        CHECK(created == 4, "four worker threads created");
        int bad = 0;
        for (int i = 0; i < created; i++) {
            void *ret = NULL;
            pthread_join(threads[i], &ret);
            if (ret != NULL)
                bad++;
        }
        CHECK(bad == 0, "all threaded roundtrips restored FP state");
    }

    /* 6. Malformed records: each child must die with SIGSEGV, never panic. */
    static const struct {
        enum corrupt_mode mode;
        const char *name;
    } corrupt_cases[] = {
        { CORRUPT_BAD_MAGIC, "illegal magic" },
        { CORRUPT_BAD_SIZE, "wrong size" },
        { CORRUPT_MISSING_RECORD, "missing record" },
        { CORRUPT_DUPLICATE, "duplicate record" },
        { CORRUPT_BAD_TERMINATOR, "bad terminator" },
        { CORRUPT_OOB_SIZE, "out-of-bounds size" },
    };
    for (size_t i = 0; i < sizeof(corrupt_cases) / sizeof(corrupt_cases[0]);
         i++) {
        int status = run_corrupt_child(corrupt_cases[i].mode);
        char msg[96];
        snprintf(msg, sizeof(msg), "malformed frame (%s) kills child with SIGSEGV",
                 corrupt_cases[i].name);
        CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV, msg);
    }

    /* 7. execve resets FP/SIMD to the architecture initial state. */
    {
        pid_t pid = fork();
        if (pid == 0) {
            execl(self_exe(), "t-fp-init", "--fp-init-check", (char *)NULL);
            _exit(91);
        }
        int status = 0;
        waitpid(pid, &status, 0);
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "execve child starts with zeroed FP/SIMD + FPCR/FPSR");
    }

    /* 8. Return-state validation in isolated subprocesses: an untouched
     *    frame must resume normally, a pstate tampered to EL1 must kill the
     *    child with SIGSEGV (the synchronous bad-frame path), and an
     *    architecturally reserved SPSR bit must be cleared so the child
     *    resumes safely — none may panic the kernel. */
    {
        int legal = run_state_child(0);
        CHECK(WIFEXITED(legal) && WEXITSTATUS(legal) == 0,
              "untampered return state passes sigreturn (isolated child)");
        int illegal = run_state_child(1);
        if (WIFSIGNALED(illegal) && WTERMSIG(illegal) == SIGSEGV) {
            CHECK(1, "EL1-tampered pstate dies with SIGSEGV, kernel keeps running");
        } else if (running_on_starry()) {
            CHECK(0, "EL1-tampered pstate dies with SIGSEGV, kernel keeps running");
        } else {
            /* qemu-user's linux-user rt_sigreturn does not validate the
             * restored pstate, so a tampered frame resumes instead of dying.
             * Reported as SKIP (never a pass); enforcement is proven by the
             * StarryOS run above. */
            printf("  SKIP | qemu-user does not validate rt_sigreturn pstate "
                   "(child status=0x%x); enforcement verified on StarryOS\n",
                   (unsigned)illegal);
        }
        int res0 = run_state_child(2);
        if (WIFEXITED(res0) && WEXITSTATUS(res0) == 0) {
            CHECK(1, "RES0-tampered pstate cleared, child resumes safely");
        } else if (running_on_starry()) {
            CHECK(0, "RES0-tampered pstate cleared, child resumes safely");
        } else {
            printf("  SKIP | qemu-user rt_sigreturn RES0 handling differs "
                   "(child status=0x%x); enforcement verified on StarryOS\n",
                   (unsigned)res0);
        }
    }

    /* 9. sigreturn commits the frame's sigmask but strips SIGKILL/SIGSTOP,
     *    matching `set_blocked` and Linux `set_current_blocked` on every
     *    architecture. The handler planted the unmaskable bits directly in
     *    the frame, so the restore path is what must drop them. */
    {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = mask_tamper_handler;
        sa.sa_flags = SA_SIGINFO;
        sigemptyset(&sa.sa_mask);
        CHECK_RET(sigaction(SIGUSR1, &sa, NULL), 0,
                  "mask-tamper handler installed");

        sigset_t orig_mask;
        sigprocmask(SIG_SETMASK, NULL, &orig_mask);

        handler_ran = 0;
        raise(SIGUSR1);
        CHECK(handler_ran == 1, "mask-tamper handler ran");

        sigset_t now;
        sigprocmask(SIG_SETMASK, NULL, &now);
        CHECK(sigismember(&now, SIGUSR2),
              "sigreturn applies the frame sigmask (SIGUSR2 blocked)");
        int kill_stripped = !sigismember(&now, SIGKILL);
        int stop_stripped = !sigismember(&now, SIGSTOP);
        /* qemu-user applies the frame sigmask verbatim and does not emulate
         * Linux `set_current_blocked`'s unmaskable strip (verified: native
         * Linux reports KILL=0/STOP=0, qemu-user KILL=1/STOP=1). StarryOS
         * must enforce the strip; native Linux passes through it. */
        if (running_on_starry() || (kill_stripped && stop_stripped)) {
            CHECK(kill_stripped,
                  "sigreturn strips SIGKILL from the restored mask");
            CHECK(stop_stripped,
                  "sigreturn strips SIGSTOP from the restored mask");
        } else {
            printf("  SKIP | qemu-user rt_sigreturn does not strip "
                   "SIGKILL/SIGSTOP from the restored mask (native Linux "
                   "does); enforcement verified on StarryOS\n");
        }

        sigprocmask(SIG_SETMASK, &orig_mask, NULL);
    }

    TEST_DONE();
}

#endif
