/*
 * aarch64 signal frames must carry and restore the full FPSIMD state.
 *
 * Linux ABI invariant: `sigcontext.__reserved` holds 16-byte-aligned TLV
 * records terminated by magic 0 / size 0. Every delivery writes exactly one
 * FPSIMD record (magic FPSIMD_MAGIC, size 528, FPSR, FPCR, V0..V31) and
 * `rt_sigreturn` installs it, so a handler may clobber every live vector
 * register and must still resume with the frame's values - including a value
 * the handler wrote back into the record. A reservation that is malformed or
 * lacks the FPSIMD record is rejected and reported as SIGSEGV
 * (`restore_sigframe`/`badframe` in `arch/arm64/kernel/signal.c`), never by
 * resuming the interrupted code.
 *
 * Delivery is deterministic: the markers are loaded immediately before a raw
 * tgkill syscall inside the same asm block, so SIGURG is delivered on the return
 * to user mode with those registers (and FPSR/FPCR) still live.
 *
 * Beyond the single-shot roundtrip this test covers SA_ONSTACK delivery,
 * sequential and four-thread concurrent roundtrips through a stateless
 * assembly handler, and the execve initial FP/SIMD state.
 *
 * x86_64 passes fpstate in a separate XSAVE payload, so this regression is
 * aarch64-only; other architectures build the shared arch_skip program.
 */
#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>

/* ---- Linux aarch64 FPSIMD signal-record ABI ----------------------------- */

#define FPSIMD_RECORD_SIZE 528u
#define RECORD_HEADER_SIZE 8u
#define RECORD_ALIGN 16u
#define RECORD_FPSR_OFFSET 8u
#define RECORD_FPCR_OFFSET 12u
#define RECORD_VREGS_OFFSET 16u
#define RESERVED_BYTES 4096u
#define VREG_COUNT 32
#define VREG_BYTES 16
#define VREG_HALF_BYTES (VREG_COUNT / 2 * VREG_BYTES)
#define VREG_ALL_BYTES (VREG_COUNT * VREG_BYTES)

_Static_assert(offsetof(mcontext_t, __reserved) == 288,
               "uc_mcontext.__reserved must sit at Linux arm64 offset 288");
_Static_assert(sizeof(((mcontext_t *)0)->__reserved) == RESERVED_BYTES,
               "the sigcontext reservation is 4096 bytes");
_Static_assert(sizeof(mcontext_t) == 4384,
               "aarch64 sigcontext is fault_address/regs/sp/pc/pstate/reserved");
_Static_assert(RECORD_VREGS_OFFSET + VREG_ALL_BYTES == FPSIMD_RECORD_SIZE,
               "the FPSIMD record is header + fpsr + fpcr + 32 vector registers");
/* The guest signal header (mirroring uapi/asm/sigcontext.h) owns FPSIMD_MAGIC;
 * pin its value instead of redefining the macro. */
_Static_assert(FPSIMD_MAGIC == 0x46508001u,
               "the guest signal header must expose the Linux arm64 FPSIMD magic");
_Static_assert(ESR_MAGIC == 0x45535201u,
               "the guest signal header must expose the Linux arm64 ESR magic");

/* FZ (bit 24) and DN (bit 25) are independent, benign FPCR control bits and the
 * cumulative FPSR flags are safe to write. Every marker is distinct so a
 * partially restored control register cannot pass. */
#define FPSR_MAIN 0x10u
#define FPCR_MAIN (1u << 24)
#define FPSR_OUTER 0x02u
#define FPCR_OUTER ((1u << 24) | (1u << 25))
#define FPSR_HANDLER 0x08u
#define FPCR_HANDLER (1u << 25)

/* execve_seeded below hardcodes these two values in asm; pin the pairing. */
_Static_assert(FPSR_PATTERN == 0x00000001u,
               "execve_seeded asm must seed the FPSR_PATTERN value");
_Static_assert(FPCR_PATTERN == 0x03000000u,
               "execve_seeded asm must seed the FPCR_PATTERN value");

/* ---- register plumbing -------------------------------------------------- */

/* `x9` points at a 16-byte-aligned 512-byte block of 128-bit patterns. */
#define LOAD_V0_V31                                 \
    "ldp q0,  q1,  [x9, #0]\n\t"                    \
    "ldp q2,  q3,  [x9, #32]\n\t"                   \
    "ldp q4,  q5,  [x9, #64]\n\t"                   \
    "ldp q6,  q7,  [x9, #96]\n\t"                   \
    "ldp q8,  q9,  [x9, #128]\n\t"                  \
    "ldp q10, q11, [x9, #160]\n\t"                  \
    "ldp q12, q13, [x9, #192]\n\t"                  \
    "ldp q14, q15, [x9, #224]\n\t"                  \
    "ldp q16, q17, [x9, #256]\n\t"                  \
    "ldp q18, q19, [x9, #288]\n\t"                  \
    "ldp q20, q21, [x9, #320]\n\t"                  \
    "ldp q22, q23, [x9, #352]\n\t"                  \
    "ldp q24, q25, [x9, #384]\n\t"                  \
    "ldp q26, q27, [x9, #416]\n\t"                  \
    "ldp q28, q29, [x9, #448]\n\t"                  \
    "ldp q30, q31, [x9, #480]\n\t"

#define STORE_V0_V31                                \
    "stp q0,  q1,  [x9, #0]\n\t"                    \
    "stp q2,  q3,  [x9, #32]\n\t"                   \
    "stp q4,  q5,  [x9, #64]\n\t"                   \
    "stp q6,  q7,  [x9, #96]\n\t"                   \
    "stp q8,  q9,  [x9, #128]\n\t"                  \
    "stp q10, q11, [x9, #160]\n\t"                  \
    "stp q12, q13, [x9, #192]\n\t"                  \
    "stp q14, q15, [x9, #224]\n\t"                  \
    "stp q16, q17, [x9, #256]\n\t"                  \
    "stp q18, q19, [x9, #288]\n\t"                  \
    "stp q20, q21, [x9, #320]\n\t"                  \
    "stp q22, q23, [x9, #352]\n\t"                  \
    "stp q24, q25, [x9, #384]\n\t"                  \
    "stp q26, q27, [x9, #416]\n\t"                  \
    "stp q28, q29, [x9, #448]\n\t"                  \
    "stp q30, q31, [x9, #480]\n\t"

#define VREG_CLOBBERS "v0", "v1", "v2", "v3", "v4", "v5", "v6", "v7",   \
    "v8", "v9", "v10", "v11", "v12", "v13", "v14", "v15",               \
    "v16", "v17", "v18", "v19", "v20", "v21", "v22", "v23",             \
    "v24", "v25", "v26", "v27", "v28", "v29", "v30", "v31"

/* ---- patterns and observations ------------------------------------------ */

static uint8_t marker[VREG_COUNT][VREG_BYTES] __attribute__((aligned(RECORD_ALIGN)));
static uint8_t outer_marker[VREG_COUNT][VREG_BYTES] __attribute__((aligned(RECORD_ALIGN)));
static uint8_t handler_junk[VREG_COUNT][VREG_BYTES] __attribute__((aligned(RECORD_ALIGN)));
static uint8_t inner_junk[VREG_COUNT][VREG_BYTES] __attribute__((aligned(RECORD_ALIGN)));
static uint8_t frame_edit[VREG_COUNT][VREG_BYTES] __attribute__((aligned(RECORD_ALIGN)));
static uint8_t inner_edit[VREG_COUNT][VREG_BYTES] __attribute__((aligned(RECORD_ALIGN)));
static uint8_t observed[VREG_COUNT][VREG_BYTES] __attribute__((aligned(RECORD_ALIGN)));
static uint8_t nested_observed[VREG_COUNT][VREG_BYTES] __attribute__((aligned(RECORD_ALIGN)));

/* Read through `mrs xN, fpsr/fpcr`, so the asm outputs must be 64-bit. */
static uint64_t fpsr_observed;
static uint64_t fpcr_observed;

static volatile sig_atomic_t handler_depth;
/* Stack address captured by signal_handler on entry; used to prove
 * SA_ONSTACK deliveries actually run on the alternate stack. */
volatile uintptr_t handler_stack_slot;
static volatile sig_atomic_t outer_seen;
static volatile sig_atomic_t inner_seen;
static volatile sig_atomic_t unexpected_handler;
static volatile sig_atomic_t frame_magic_ok[2];
static volatile sig_atomic_t frame_size_ok[2];
static volatile sig_atomic_t frame_layout_ok[2];
static volatile sig_atomic_t frame_vregs_ok[2];
static volatile sig_atomic_t frame_control_ok[2];
static volatile sig_atomic_t nested_vregs_ok;

static void fill_pattern(uint8_t (*pattern)[VREG_BYTES], uint8_t tag)
{
    for (unsigned int reg = 0; reg < VREG_COUNT; ++reg) {
        for (unsigned int byte = 0; byte < VREG_BYTES; ++byte) {
            pattern[reg][byte] = (uint8_t)(tag ^ (reg * 17u) ^ (byte * 31u) ^ (reg << 4));
        }
    }
}

static uint32_t read_u32(const uint8_t *bytes)
{
    uint32_t value;
    memcpy(&value, bytes, sizeof(value));
    return value;
}

static void write_u32(uint8_t *bytes, uint32_t value)
{
    memcpy(bytes, &value, sizeof(value));
}

static uint64_t read_fpsr(void)
{
    uint64_t value;
    __asm__ volatile("mrs %0, fpsr" : "=r"(value));
    return value;
}

static uint64_t read_fpcr(void)
{
    uint64_t value;
    __asm__ volatile("mrs %0, fpcr" : "=r"(value));
    return value;
}

static void write_fp_control(uint64_t fpsr, uint64_t fpcr)
{
    __asm__ volatile("msr fpsr, %0\n\tmsr fpcr, %1\n\tisb" ::"r"(fpsr), "r"(fpcr));
}

/* Walks the reservation the way Linux parses it: 16-byte-aligned TLV records
 * terminated by a magic == 0 / size == 0 record. Returns non-zero when exactly
 * one well-formed FPSIMD record was found and reports the terminator. */
static int find_fpsimd_record(uint8_t *reserved, size_t *record_offset, int *terminator)
{
    size_t offset = 0;
    int found = 0;

    *record_offset = 0;
    *terminator = 0;
    while (offset + RECORD_HEADER_SIZE <= RESERVED_BYTES) {
        uint32_t magic = read_u32(reserved + offset);
        uint32_t size = read_u32(reserved + offset + 4);

        if (magic == 0 && size == 0) {
            *terminator = 1;
            break;
        }
        if (size < RECORD_HEADER_SIZE || size % RECORD_ALIGN != 0 ||
            size > RESERVED_BYTES - offset) {
            return 0;
        }
        if (magic == FPSIMD_MAGIC) {
            if (found || size != FPSIMD_RECORD_SIZE) {
                return 0;
            }
            *record_offset = offset;
            found = 1;
        }
        offset += size;
    }
    return found;
}

static void signal_handler(int signo, siginfo_t *info, void *opaque)
{
    int stack_probe_local;
    handler_stack_slot = (uintptr_t)&stack_probe_local;
    int level = handler_depth + 1;
    int slot;
    uint8_t *reserved;
    size_t record_offset = 0;
    int terminator = 0;
    int found;
    const uint8_t *expected_vregs;
    uint32_t expected_fpsr;
    uint32_t expected_fpcr;
    const void *junk;
    ucontext_t *context = opaque;

    (void)info;
    handler_depth = level;
    if (signo != SIGURG || level > 2) {
        unexpected_handler = 1;
        handler_depth = level - 1;
        return;
    }
    slot = level - 1;

    reserved = (uint8_t *)(void *)&context->uc_mcontext.__reserved[0];
    found = find_fpsimd_record(reserved, &record_offset, &terminator);

    /* Clobber every live vector register inline, so any value surviving
     * rt_sigreturn can only have come from the frame the kernel installed. A
     * helper call is deliberately avoided: its AAPCS d8-d15 callee-save
     * restore would put part of the clobbered state back. */
    junk = slot == 0 ? (const void *)handler_junk : (const void *)inner_junk;
    __asm__ volatile("mov x9, %[src]\n\t" LOAD_V0_V31
                     :
                     : [src] "r"(junk)
                     : "x9", VREG_CLOBBERS, "memory");
    if (slot == 0) {
        outer_seen = 1;
    } else {
        inner_seen = 1;
    }

    frame_magic_ok[slot] = found;
    frame_size_ok[slot] = found && read_u32(reserved + record_offset + 4) == FPSIMD_RECORD_SIZE;
    frame_layout_ok[slot] = found && terminator == 1;
    if (!found) {
        /* Nothing sane to verify or edit; the outer level still reports the
         * missing record through the live-register comparison. */
        handler_depth = level - 1;
        return;
    }

    expected_vregs = slot == 0 ? &marker[0][0] : &outer_marker[0][0];
    expected_fpsr = slot == 0 ? FPSR_MAIN : FPSR_OUTER;
    expected_fpcr = slot == 0 ? FPCR_MAIN : FPCR_OUTER;
    frame_vregs_ok[slot] =
        memcmp(reserved + record_offset + RECORD_VREGS_OFFSET, expected_vregs, VREG_ALL_BYTES) == 0;
    frame_control_ok[slot] =
        read_u32(reserved + record_offset + RECORD_FPSR_OFFSET) == expected_fpsr &&
        read_u32(reserved + record_offset + RECORD_FPCR_OFFSET) == expected_fpcr;

    if (slot == 0) {
        pid_t pid = getpid();
        pid_t tid = gettid();

        /* Nested delivery: a second SIGURG (SA_NODEFER keeps it unblocked) must
         * capture this handler's live state into its own record, and returning
         * from it must install that record without disturbing the pending outer
         * frame. */
        __asm__ volatile("mov x9, %[src]\n\t" LOAD_V0_V31
                         "msr fpsr, %[fpsr]\n\t"
                         "msr fpcr, %[fpcr]\n\t"
                         "isb\n\t"
                         "mov x0, %[pid]\n\t"
                         "mov x1, %[tid]\n\t"
                         "mov x2, %[signo]\n\t"
                         "mov x8, %[tgkill]\n\t"
                         "svc #0\n\t"
                         "mov x9, %[dst]\n\t" STORE_V0_V31
                         :
                         : [src] "r"(outer_marker), [dst] "r"(nested_observed),
                           [pid] "r"((uint64_t)pid), [tid] "r"((uint64_t)tid),
                           [signo] "r"((uint64_t)SIGURG), [tgkill] "r"((uint64_t)SYS_tgkill),
                           [fpsr] "r"((uint64_t)FPSR_OUTER), [fpcr] "r"((uint64_t)FPCR_OUTER)
                         : "x0", "x1", "x2", "x8", "x9", VREG_CLOBBERS, "memory");

        nested_vregs_ok = memcmp(&nested_observed[0][0], inner_edit, VREG_HALF_BYTES) == 0 &&
                          memcmp(&nested_observed[VREG_COUNT / 2][0],
                                 &outer_marker[VREG_COUNT / 2][0],
                                 VREG_HALF_BYTES) == 0;

        /* Publish the edits the outer rt_sigreturn must install. */
        memcpy(reserved + record_offset + RECORD_VREGS_OFFSET + VREG_HALF_BYTES,
               &frame_edit[VREG_COUNT / 2][0], VREG_HALF_BYTES);
        write_u32(reserved + record_offset + RECORD_FPSR_OFFSET, FPSR_HANDLER);
        write_u32(reserved + record_offset + RECORD_FPCR_OFFSET, FPCR_HANDLER);
    } else {
        /* Only the low half is edited: the untouched high half of the inner
         * record must still return this handler's marker values. */
        memcpy(reserved + record_offset + RECORD_VREGS_OFFSET, inner_edit, VREG_HALF_BYTES);
    }
    handler_depth = level - 1;
}

/* ---- rejected frames ---------------------------------------------------- */

/* Linux rejects a reservation that is malformed or has no FPSIMD record and
 * `rt_sigreturn` then injects SIGSEGV instead of resuming the interrupted code.
 * Every case below corrupts the handler's own frame in a forked child, so the
 * parent observes the kill and a normal resume shows up as a distinct exit. */
enum bad_frame_case {
    BAD_FRAME_MISSING,
    BAD_FRAME_DUPLICATE,
    BAD_FRAME_SIZE,
    BAD_FRAME_OVERRUN,
    BAD_FRAME_UNTERMINATED,
};

/* Distinct exit code for a child that resumed past a rejected frame. */
#define BAD_FRAME_RESUMED_EXIT 42

/* Distinctive control markers: one cumulative FPSR flag and the FPCR default-NaN
 * bit, both benign and never touched by the integer code in this child. The
 * architectural initial state is zero, so reading them back proves the
 * interrupted state stayed live across the rejection. */
#define BADFRAME_FPSR 0x10u
#define BADFRAME_FPCR (1u << 25)

static volatile sig_atomic_t active_bad_frame_case;
static _Atomic uintptr_t bad_frame_saved_sp;
_Static_assert(ATOMIC_LONG_LOCK_FREE == 2, "signal handlers require lock-free SP access");

static void bad_frame_handler(int signo, siginfo_t *info, void *opaque)
{
    size_t record_offset = 0;
    int terminator = 0;
    uint8_t *reserved;
    ucontext_t *context = opaque;

    (void)info;
    if (signo != SIGURG) {
        return;
    }
    reserved = (uint8_t *)(void *)&context->uc_mcontext.__reserved[0];
    if (!find_fpsimd_record(reserved, &record_offset, &terminator) || !terminator) {
        /* Only a well-formed list is worth corrupting; otherwise the child
         * falls back to its resume marker. */
        return;
    }
    switch (active_bad_frame_case) {
    case BAD_FRAME_MISSING:
        /* Drop the record so the list is just its terminator. */
        write_u32(reserved, 0);
        write_u32(reserved + 4, 0);
        bad_frame_saved_sp = context->uc_mcontext.sp;
        break;
    case BAD_FRAME_DUPLICATE:
        /* A second FPSIMD record, with the terminator moved behind it. */
        memcpy(reserved + FPSIMD_RECORD_SIZE, reserved, FPSIMD_RECORD_SIZE);
        write_u32(reserved + 2 * FPSIMD_RECORD_SIZE, 0);
        write_u32(reserved + 2 * FPSIMD_RECORD_SIZE + 4, 0);
        break;
    case BAD_FRAME_SIZE:
        /* In-range size that is not the ABI record size. */
        write_u32(reserved + 4, 2 * FPSIMD_RECORD_SIZE);
        break;
    case BAD_FRAME_OVERRUN:
        /* Declared size runs past the reservation. */
        write_u32(reserved + 4, RESERVED_BYTES + 16);
        break;
    case BAD_FRAME_UNTERMINATED:
        /* Fill the rest with ignored ESR records: the list never terminates. */
        for (size_t offset = record_offset + FPSIMD_RECORD_SIZE;
             offset + RECORD_HEADER_SIZE <= RESERVED_BYTES;
             offset += RECORD_ALIGN) {
            write_u32(reserved + offset, ESR_MAGIC);
            write_u32(reserved + offset + 4, RECORD_ALIGN);
        }
        break;
    }
}

static void check_bad_frame_case(const char *description, int case_index)
{
    char message[192];
    pid_t child = fork();
    int status = 0;
    pid_t waited;
    int observed;

    if (child == 0) {
        struct sigaction action;

        active_bad_frame_case = case_index;
        memset(&action, 0, sizeof(action));
        action.sa_sigaction = bad_frame_handler;
        action.sa_flags = SA_SIGINFO | SA_NODEFER;
        sigemptyset(&action.sa_mask);
        if (sigaction(SIGURG, &action, NULL) != 0) {
            _exit(BAD_FRAME_RESUMED_EXIT);
        }
        (void)syscall(SYS_tgkill, getpid(), gettid(), SIGURG);
        fprintf(stderr, "  RESUMED | %s | rejected frame resumed\n", description);
        _exit(BAD_FRAME_RESUMED_EXIT);
    }
    if (child < 0) {
        CHECK(0, "fork a bad-frame child");
        return;
    }

    waited = waitpid(child, &status, 0);
    observed = waited == child ? status : -1;
    snprintf(message, sizeof(message), "%s (wait status=0x%x)", description,
             (unsigned int)observed);
    CHECK(waited == child && WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV, message);
}

/* A rejected frame must leave the interrupted FP state live: Linux only drops
 * the CPU ownership of the saved state (`fpsimd_flush_task_state`) and never
 * clears register contents. The interrupted code publishes a distinctive
 * control state before self-delivering, and the SIGSEGV handler reads it before
 * any other work, so "left live" and "reset to the initial state" differ. */
static void badframe_segv_handler(int signo, siginfo_t *info, void *opaque)
{
    uint64_t fpsr;
    uint64_t fpcr;
    int kept;

    (void)opaque;
    __asm__ volatile("mrs %0, fpsr\n\tmrs %1, fpcr" : "=r"(fpsr), "=r"(fpcr));
    kept = ((uint32_t)fpsr & BADFRAME_FPSR) == BADFRAME_FPSR &&
           ((uint32_t)fpcr & BADFRAME_FPCR) == BADFRAME_FPCR;
    /* Linux reads the interrupted SP before rejecting the FPSIMD record.
     * It points into the mapped stack, not at the handler's return frame. */
    uintptr_t saved_sp = bad_frame_saved_sp;
    if (signo != SIGSEGV || !info || !saved_sp || (uintptr_t)info->si_addr != saved_sp) {
        _exit(2);
    }
    if (info->si_code != SEGV_ACCERR) {
        _exit(3);
    }
    _exit(kept ? 0 : 1);
}

static void check_rejected_frame_keeps_live_fp(void)
{
    char message[192];
    pid_t child = fork();
    int status = 0;
    pid_t waited;

    if (child == 0) {
        struct sigaction action;

        write_fp_control(BADFRAME_FPSR, BADFRAME_FPCR);
        active_bad_frame_case = BAD_FRAME_MISSING;
        memset(&action, 0, sizeof(action));
        action.sa_sigaction = bad_frame_handler;
        action.sa_flags = SA_SIGINFO | SA_NODEFER;
        sigemptyset(&action.sa_mask);
        if (sigaction(SIGURG, &action, NULL) != 0) {
            _exit(BAD_FRAME_RESUMED_EXIT);
        }
        memset(&action, 0, sizeof(action));
        action.sa_sigaction = badframe_segv_handler;
        action.sa_flags = SA_SIGINFO;
        sigemptyset(&action.sa_mask);
        if (sigaction(SIGSEGV, &action, NULL) != 0) {
            _exit(BAD_FRAME_RESUMED_EXIT);
        }
        (void)syscall(SYS_tgkill, getpid(), gettid(), SIGURG);
        fprintf(stderr, "  RESUMED | rejected frame resumed\n");
        _exit(BAD_FRAME_RESUMED_EXIT);
    }
    if (child < 0) {
        CHECK(0, "fork a bad-frame child");
        return;
    }

    waited = waitpid(child, &status, 0);
    snprintf(message, sizeof(message),
             "rejected frame keeps live FP and reports saved SP with SEGV_ACCERR (wait status=0x%x)",
             (unsigned int)(waited == child ? status : -1));
    CHECK(waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 0, message);
}

/* Sets the markers live, self-delivers SIGURG through a raw tgkill syscall, and
 * copies the live vector registers right after rt_sigreturn returns. */
static void run_signal_round(pid_t pid, pid_t tid)
{
    uint64_t fpsr_before = read_fpsr();
    uint64_t fpcr_before = read_fpcr();

    __asm__ volatile("mov x9, %[src]\n\t" LOAD_V0_V31
                     "msr fpsr, %[fpsr]\n\t"
                     "msr fpcr, %[fpcr]\n\t"
                     "isb\n\t"
                     "mov x0, %[pid]\n\t"
                     "mov x1, %[tid]\n\t"
                     "mov x2, %[signo]\n\t"
                     "mov x8, %[tgkill]\n\t"
                     "svc #0\n\t"
                     "mov x9, %[dst]\n\t" STORE_V0_V31
                     "mrs %[fpsr_out], fpsr\n\t"
                     "mrs %[fpcr_out], fpcr\n\t"
                     : [fpsr_out] "=r"(fpsr_observed), [fpcr_out] "=r"(fpcr_observed)
                     : [src] "r"(marker), [dst] "r"(observed),
                       [pid] "r"((uint64_t)pid), [tid] "r"((uint64_t)tid),
                       [signo] "r"((uint64_t)SIGURG), [tgkill] "r"((uint64_t)SYS_tgkill),
                       [fpsr] "r"((uint64_t)FPSR_MAIN), [fpcr] "r"((uint64_t)FPCR_MAIN)
                     : "x0", "x1", "x2", "x8", "x9", VREG_CLOBBERS, "memory");

    write_fp_control(fpsr_before, fpcr_before);
}

/* ---- concurrency and execve initial-state coverage ---------------------- */

#define FPBUF_BYTES (32 * 16 + 4 + 4) /* vregs + fpcr + fpsr */
/* FPCR/FPSR slots must hold architecturally writable values: hardware masks
 * reserved bits, so arbitrary pattern bytes would never read back equal. */
#define FPCR_PATTERN 0x03000000u /* FZ | DN */
#define FPSR_PATTERN 0x00000001u /* IOC */

/* void fp_sig_roundtrip(const unsigned char *pre, unsigned char *post,
 *                       int sig, int pid, int tid,
 *                       uint32_t fpcr, uint32_t fpsr);
 * Loads V0-V31 from `pre` and arms FPCR/FPSR directly from arguments, issues a
 * raw tgkill syscall, then stores the post-signal registers into `post`.
 * AAPCS64 callee-saved d8-d15 and the caller's FPCR/FPSR are saved on entry
 * and restored after the post sample, so this helper keeps its C call
 * contract. No libc call may sit between the load and the store. */
__asm__(
    ".text\n"
    ".balign 4\n"
    ".global fp_sig_roundtrip\n"
    "fp_sig_roundtrip:\n"
    "sub  sp, sp, #96\n"
    "str  x1, [sp, #80]\n"
    "str  x2, [sp, #88]\n"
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
    "mov  x8, #131\n"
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

/* void fp_read_all(unsigned char *buf) — snapshot V0-V31/FPCR/FPSR.
 * Read-only: it modifies no architectural register, so no save/restore is
 * needed. */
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

/* External linkage and GOT-indirect addressing: LLVM renames internal-linkage
 * symbols that module-level asm references, and the test may link as a -fPIC
 * shared object. `pattern_b` is loaded by the assembly handler; `handler_ran`
 * is incremented by it as a delivery counter so every round can prove its
 * signal actually ran. */
unsigned char pattern_b[FPBUF_BYTES] __attribute__((aligned(16)));
volatile sig_atomic_t handler_ran;

/* execve seed image and the pre-CRT snapshot stay external-linkage globals:
 * module-level asm cannot reliably name LLVM-internalized symbols (see the
 * note on pattern_b above). */
unsigned char exec_seed_pattern[FPBUF_BYTES] __attribute__((aligned(16)));
unsigned char fp_entry_snapshot[FPBUF_BYTES] __attribute__((aligned(16)));

/* fp_exec_entry becomes the ELF entry point (linked with
 * -Wl,-e,fp_exec_entry, static, no interpreter): the kernel transfers
 * control here before CRT or libc runs, so the captured registers are
 * exactly the state execve left behind - no user startup code can have
 * rewritten them yet. Afterwards it jumps to the ordinary CRT _start. */
__asm__(
    ".text\n"
    ".balign 4\n"
    ".global fp_exec_entry\n"
    "fp_exec_entry:\n"
    "    adrp x9, fp_entry_snapshot\n"
    "    add  x9, x9, :lo12:fp_entry_snapshot\n"
    STORE_V0_V31 "\n"
    "    mrs  x10, fpcr\n"
    "    str  w10, [x9, #512]\n"
    "    mrs  x11, fpsr\n"
    "    str  w11, [x9, #516]\n"
    "    b    _start\n");

/* long execve_seeded(path, argv, envp) - seed V0-V31 from exec_seed_pattern
 * and FPCR/FPSR with the legal nonzero pattern values, then issue the raw
 * execve syscall with no C instruction between the seed and the svc, so the
 * new image can only ever observe the kernel's reset. Returns -errno when
 * execve fails; it does not return on success. */
__asm__(
    ".text\n"
    ".balign 4\n"
    ".global execve_seeded\n"
    "execve_seeded:\n"
    "    mov  x13, x0\n"
    "    mov  x14, x1\n"
    "    mov  x15, x2\n"
    "    adrp x9, exec_seed_pattern\n"
    "    add  x9, x9, :lo12:exec_seed_pattern\n"
    LOAD_V0_V31 "\n"
    "    mov  x10, #0x00000001\n"
    "    msr  fpsr, x10\n"
    "    mov  x11, #0x03000000\n"
    "    msr  fpcr, x11\n"
    "    isb\n"
    "    mov  x0, x13\n"
    "    mov  x1, x14\n"
    "    mov  x2, x15\n"
    "    mov  x8, #221\n"
    "    svc  #0\n"
    "    ret\n");

/* void fp_clobber_handler(int sig) — dedicated assembly signal-handler
 * boundary with no C call contract: the kernel restores every register from
 * the signal frame at sigreturn, so this handler may overwrite all of
 * V0-V31 plus FPCR/FPSR and clobber the GPRs freely. Stateless, so worker
 * threads may share it. */
__asm__(
    ".text\n"
    ".balign 4\n"
    ".global fp_clobber_handler\n"
    "fp_clobber_handler:\n"
    "adrp x9, :got:handler_ran\n"
    "ldr  x9, [x9, #:got_lo12:handler_ran]\n"
    "1:\n"
    "ldaxr w10, [x9]\n"
    "add  w10, w10, #1\n"
    "stlxr w11, w10, [x9]\n"
    "cbnz w11,1b\n"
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

void fp_sig_roundtrip(const unsigned char *pre, unsigned char *post, int sig,
                      int pid, int tid, uint32_t fpcr, uint32_t fpsr);
void fp_read_all(unsigned char *buf);
void fp_clobber_handler(int sig);
long execve_seeded(const char *path, char *const argv[], char *const envp[]);

/* The roundtrip buffers carry the vregs plus the live FPCR/FPSR tail, so this
 * fill differs from `fill_pattern` above (record layout only). */
static void fill_roundtrip_pattern(unsigned char *buf, unsigned char seed)
{
    for (size_t i = 0; i < FPBUF_BYTES; i++)
        buf[i] = (unsigned char)(seed + (i * 7u));
    uint32_t fpcr = FPCR_PATTERN;
    uint32_t fpsr = FPSR_PATTERN;
    memcpy(buf + 32 * 16, &fpcr, sizeof(fpcr));
    memcpy(buf + 32 * 16 + 4, &fpsr, sizeof(fpsr));
}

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

/* Sequential control: the loop without concurrency, to separate
 * iteration-state pollution from a genuine cross-thread race. Success paths
 * are silent; diagnostics print only on failure. */
static int sequential_roundtrips(void)
{
    unsigned char pre[FPBUF_BYTES] __attribute__((aligned(16)));
    unsigned char post[FPBUF_BYTES] __attribute__((aligned(16)));
    for (int iter = 0; iter < 30; iter++) {
        fill_roundtrip_pattern(pre, (unsigned char)(0xC0 + iter));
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

static void *thread_roundtrip(void *arg)
{
    long id = (long)arg;
    unsigned char pre[FPBUF_BYTES] __attribute__((aligned(16)));
    unsigned char post[FPBUF_BYTES] __attribute__((aligned(16)));
    for (int iter = 0; iter < 50; iter++) {
        fill_roundtrip_pattern(pre, (unsigned char)(0x20 + id * 16 + iter));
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

int main(int argc, char **argv)
{
    /* fp_exec_entry snapshotted V0-V31/FPCR/FPSR at the ELF entry, before
     * CRT or libc ran, so this check sees only what execve left behind -
     * user startup code cannot mask a missing kernel reset. */
    if (argc > 1 && strcmp(argv[1], "--fp-init-check") == 0) {
        for (size_t i = 0; i < FPBUF_BYTES; i++) {
            if (fp_entry_snapshot[i] != 0)
                return 1;
        }
        return 0;
    }

    struct sigaction action;
    sigset_t unblock;
    pid_t pid;
    pid_t tid;

    TEST_START("aarch64 signal frames carry and restore FPSIMD state");

    fill_pattern(marker, 0x11);
    fill_pattern(outer_marker, 0x27);
    fill_pattern(handler_junk, 0x5a);
    fill_pattern(inner_junk, 0x3c);
    fill_pattern(frame_edit, 0x6d);
    fill_pattern(inner_edit, 0x84);

    memset(&action, 0, sizeof(action));
    action.sa_sigaction = signal_handler;
    action.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigemptyset(&action.sa_mask);
    CHECK(sigaction(SIGURG, &action, NULL) == 0,
          "install SA_SIGINFO|SA_NODEFER SIGURG handler");

    sigemptyset(&unblock);
    sigaddset(&unblock, SIGURG);
    CHECK(sigprocmask(SIG_UNBLOCK, &unblock, NULL) == 0, "SIGURG is unblocked");

    pid = getpid();
    tid = gettid();
    run_signal_round(pid, tid);

    CHECK(outer_seen == 1, "self-delivered SIGURG reached the handler");
    CHECK(inner_seen == 1, "nested SIGURG (SA_NODEFER) reached the handler");
    CHECK(unexpected_handler == 0, "the handler only observed the expected deliveries");
    CHECK(handler_depth == 0, "the handler returned through ordinary nesting");

    CHECK(frame_magic_ok[0], "outer frame carries an FPSIMD record (magic 0x46508001)");
    CHECK(frame_size_ok[0], "outer FPSIMD record declares the Linux 528-byte size");
    CHECK(frame_layout_ok[0], "outer reservation ends with a null terminator record");
    CHECK(frame_vregs_ok[0], "outer FPSIMD record mirrors the interrupted V0..V31");
    CHECK(frame_control_ok[0], "outer FPSIMD record mirrors the interrupted FPSR/FPCR");

    CHECK(frame_magic_ok[1], "nested frame carries its own FPSIMD record");
    CHECK(frame_size_ok[1], "nested FPSIMD record declares the Linux 528-byte size");
    CHECK(frame_layout_ok[1], "nested reservation ends with a null terminator record");
    CHECK(frame_vregs_ok[1], "nested FPSIMD record mirrors the outer handler's V0..V31");
    CHECK(frame_control_ok[1], "nested FPSIMD record mirrors the outer handler's FPSR/FPCR");
    CHECK(nested_vregs_ok, "inner rt_sigreturn installs only the inner record");

    CHECK(memcmp(&observed[0][0], marker, VREG_HALF_BYTES) == 0,
          "rt_sigreturn restores the interrupted V0..V15");
    CHECK(memcmp(&observed[VREG_COUNT / 2][0], &frame_edit[VREG_COUNT / 2][0],
                 VREG_HALF_BYTES) == 0,
          "rt_sigreturn installs the handler's V16..V31 frame edit");
    CHECK((uint32_t)fpcr_observed == FPCR_HANDLER, "rt_sigreturn installs the handler's FPCR");
    CHECK((uint32_t)fpsr_observed == FPSR_HANDLER, "rt_sigreturn installs the handler's FPSR");

    check_bad_frame_case("frame without an FPSIMD record is reported as SIGSEGV",
                         BAD_FRAME_MISSING);
    check_bad_frame_case("frame with a duplicated FPSIMD record is reported as SIGSEGV",
                         BAD_FRAME_DUPLICATE);
    check_bad_frame_case("frame with a non-ABI FPSIMD record size is reported as SIGSEGV",
                         BAD_FRAME_SIZE);
    check_bad_frame_case("frame whose record overruns the reservation is reported as SIGSEGV",
                         BAD_FRAME_OVERRUN);
    check_bad_frame_case("frame without a terminator record is reported as SIGSEGV",
                         BAD_FRAME_UNTERMINATED);
    check_rejected_frame_keeps_live_fp();

    /* SA_ONSTACK: the same roundtrip while the handler runs on the alternate
     * signal stack. */
    {
        stack_t ss;
        stack_t old_ss;
        struct sigaction old_action;
        ss.ss_sp = malloc(SIGSTKSZ);
        ss.ss_size = SIGSTKSZ;
        ss.ss_flags = 0;
        CHECK(ss.ss_sp != NULL, "allocate alternate signal stack");
        if (ss.ss_sp != NULL) {
            CHECK(sigaltstack(NULL, &old_ss) == 0,
                  "query previous signal stack");
            CHECK(sigaltstack(&ss, NULL) == 0,
                  "alternate signal stack installed");
            memset(&action, 0, sizeof(action));
            action.sa_sigaction = signal_handler;
            action.sa_flags = SA_SIGINFO | SA_NODEFER | SA_ONSTACK;
            sigemptyset(&action.sa_mask);
            CHECK(sigaction(SIGURG, NULL, &old_action) == 0,
                  "query previous SIGURG action");
            CHECK(sigaction(SIGURG, &action, NULL) == 0,
                  "SA_ONSTACK SIGURG handler installed");
            outer_seen = 0;
            inner_seen = 0;
            unexpected_handler = 0;
            handler_depth = 0;
            nested_vregs_ok = 0;
            for (int slot = 0; slot < 2; slot++) {
                frame_magic_ok[slot] = 0;
                frame_size_ok[slot] = 0;
                frame_layout_ok[slot] = 0;
                frame_vregs_ok[slot] = 0;
                frame_control_ok[slot] = 0;
            }
            run_signal_round(pid, tid);
            CHECK(outer_seen == 1 && inner_seen == 1 &&
                      unexpected_handler == 0 && handler_depth == 0,
                  "SA_ONSTACK handler delivered");
            CHECK(handler_stack_slot >= (uintptr_t)ss.ss_sp &&
                      handler_stack_slot <
                          (uintptr_t)ss.ss_sp + SIGSTKSZ,
                  "SA_ONSTACK handler stack pointer lies inside the "
                  "alternate stack");
            CHECK(frame_magic_ok[0] && frame_vregs_ok[0] &&
                      frame_control_ok[0],
                  "alt-stack frame mirrors the interrupted FPSIMD state");
            CHECK(memcmp(&observed[0][0], marker, VREG_HALF_BYTES) == 0 &&
                      memcmp(&observed[VREG_COUNT / 2][0],
                             &frame_edit[VREG_COUNT / 2][0],
                             VREG_HALF_BYTES) == 0 &&
                      (uint32_t)fpcr_observed == FPCR_HANDLER &&
                      (uint32_t)fpsr_observed == FPSR_HANDLER,
                  "FP state restored for a handler on the alternate stack");
            /* Restore the previous stack and SIGURG action before freeing so
             * later deliveries never target the freed alternate stack. */
            CHECK(sigaltstack(&old_ss, NULL) == 0,
                  "previous signal stack restored");
            CHECK(sigaction(SIGURG, &old_action, NULL) == 0,
                  "previous SIGURG action restored");
            free(ss.ss_sp);
        }
    }

    /* Sequential control, then the threaded hammer: the stateless assembly
     * handler shares safely across threads, so per-thread restore correctness
     * is asserted under real concurrency. */
    memset(&action, 0, sizeof(action));
    action.sa_handler = fp_clobber_handler;
    sigemptyset(&action.sa_mask);
    CHECK(sigaction(SIGUSR1, &action, NULL) == 0,
          "stateless assembly SIGUSR1 handler installed");
    int seq_signal_base = handler_ran;
    CHECK(sequential_roundtrips() == 0,
          "30 sequential roundtrips restore FP state without concurrency");
    CHECK(handler_ran - seq_signal_base == 30,
          "each sequential round delivered its signal");
    {
        pthread_t threads[4];
        long ids[4];
        int created = 0;
        int thread_signal_base = handler_ran;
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
        CHECK(handler_ran - thread_signal_base == created * 50,
              "every threaded round delivered its signal");
    }

    /* execve resets FP/SIMD to the architecture initial state. The child
     * seeds V0-V31 and FPCR/FPSR in assembly immediately before a raw
     * execve syscall (execve_seeded runs no C between the seed and the
     * svc), and the new image snapshots every register in its ELF entry
     * (fp_exec_entry) before CRT or libc can rewrite them - so a pass can
     * only come from the kernel's reset, never from user startup code. */
    {
        static char *const child_argv[] = { (char *)"t-fp-init",
                                            (char *)"--fp-init-check",
                                            NULL };
        static char *const child_envp[] = { NULL };
        memset(exec_seed_pattern, 0x77, sizeof(exec_seed_pattern));

        pid_t child = fork();
        if (child < 0) {
            CHECK(0, "fork for execve initial-state check");
        } else if (child == 0) {
            /* Path/argv/envp are prepared before the asm seed; the execve
             * itself is issued from inside execve_seeded. */
            execve_seeded(self_exe(), child_argv, child_envp);
            _exit(91);
        } else {
            int status = 0;
            pid_t reaped;
            do {
                reaped = waitpid(child, &status, 0);
            } while (reaped < 0 && errno == EINTR);
            CHECK(reaped == child, "execve child reaped by waitpid");
            CHECK(WIFEXITED(status), "execve child exited normally");
            CHECK(!(WIFEXITED(status) && WEXITSTATUS(status) == 91),
                  "execve child did not fail to exec");
            CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
                  "execve child starts with zeroed FP/SIMD + FPCR/FPSR");
        }
    }

    TEST_DONE();
}
