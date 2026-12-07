/* bugfix-sigreturn-fp-restore — aarch64 sigreturn must restore FP/SIMD state.
 *
 * POSIX requires the FP/SIMD register state (q0-q31, fpcr, fpsr) observed at
 * signal delivery to be restored when the handler returns via sigreturn.  A
 * handler (or anything it calls) may freely clobber FP registers; the
 * interrupted context must not observe those changes afterwards.
 *
 * Method: arm q0-q7 with a known pattern, raise SIGUSR1, let the handler
 * overwrite q0-q7 with a different pattern, then capture q0-q7 immediately
 * after raise() returns.  A kernel that skips FP state capture/restore on
 * signal delivery resumes the interrupted context with the handler's values
 * and this test fails (red).  With a correct signal frame the captured
 * registers match the pre-signal pattern (green).
 */
#include "test_framework.h"
#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>

#if defined(__aarch64__)

#define NQ 8
#define QBYTES 16
#define PATBYTES (NQ * QBYTES)

static unsigned char pat_pre[PATBYTES];
static unsigned char pat_handler[PATBYTES];
static unsigned char pat_post[PATBYTES];
static volatile sig_atomic_t handled = 0;

static void fill_pattern(unsigned char *buf, unsigned char seed)
{
    for (int i = 0; i < PATBYTES; i++)
        buf[i] = (unsigned char)(seed + (i % 251));
}

/* Signal context: deliberately clobber q0-q7 with the handler pattern. */
static void clobbering_handler(int sig)
{
    (void)sig;
    handled = 1;
    __asm__ volatile(
        "ldr q0, [%0]\n\t"
        "ldr q1, [%0, #16]\n\t"
        "ldr q2, [%0, #32]\n\t"
        "ldr q3, [%0, #48]\n\t"
        "ldr q4, [%0, #64]\n\t"
        "ldr q5, [%0, #80]\n\t"
        "ldr q6, [%0, #96]\n\t"
        "ldr q7, [%0, #112]\n\t"
        :
        : "r"(pat_handler)
        : "v0", "v1", "v2", "v3", "v4", "v5", "v6", "v7", "memory");
}

int main(void)
{
    TEST_START("bugfix-sigreturn-fp-restore");

    fill_pattern(pat_pre, 0x11);
    fill_pattern(pat_handler, 0x91);

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = clobbering_handler;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = 0;
    CHECK_RET(sigaction(SIGUSR1, &sa, NULL), 0,
              "sigaction(SIGUSR1) installs the FP-clobbering handler");

    /* Arm q0-q7 with the pre-signal pattern immediately before delivery. */
    __asm__ volatile(
        "ldr q0, [%0]\n\t"
        "ldr q1, [%0, #16]\n\t"
        "ldr q2, [%0, #32]\n\t"
        "ldr q3, [%0, #48]\n\t"
        "ldr q4, [%0, #64]\n\t"
        "ldr q5, [%0, #80]\n\t"
        "ldr q6, [%0, #96]\n\t"
        "ldr q7, [%0, #112]\n\t"
        :
        : "r"(pat_pre)
        : "v0", "v1", "v2", "v3", "v4", "v5", "v6", "v7", "memory");

    raise(SIGUSR1);

    /* Capture q0-q7 before anything else can touch them. */
    __asm__ volatile(
        "str q0, [%0]\n\t"
        "str q1, [%0, #16]\n\t"
        "str q2, [%0, #32]\n\t"
        "str q3, [%0, #48]\n\t"
        "str q4, [%0, #64]\n\t"
        "str q5, [%0, #80]\n\t"
        "str q6, [%0, #96]\n\t"
        "str q7, [%0, #112]\n\t"
        :
        : "r"(pat_post)
        : "memory");

    CHECK(handled == 1, "SIGUSR1 handler ran before sigreturn");
    CHECK(memcmp(pat_post, pat_pre, PATBYTES) == 0,
          "q0-q7 restored to pre-signal values after handler clobbered them");

    if (memcmp(pat_post, pat_pre, PATBYTES) != 0) {
        int diff = -1;
        for (int i = 0; i < PATBYTES; i++) {
            if (pat_post[i] != pat_pre[i]) {
                diff = i;
                break;
            }
        }
        printf("  INFO | first diff at byte %d (q reg %d, byte %d in reg)\n",
               diff, diff / 16, diff % 16);
        printf("  INFO | pre  =");
        for (int i = 0; i < PATBYTES; i++)
            printf(" %02x", pat_pre[i]);
        printf("\n  INFO | post =");
        for (int i = 0; i < PATBYTES; i++)
            printf(" %02x", pat_post[i]);
        printf("\n");
    }

    TEST_DONE();
}

#else /* !__aarch64__ */

int main(void)
{
    TEST_START("bugfix-sigreturn-fp-restore");
    printf("  SKIP | aarch64-only: FP signal-frame capture/restore is being "
           "implemented for aarch64; x86_64 already restores FP state and "
           "riscv64/loongarch64 keep current behaviour (tracked separately)\n");
    TEST_DONE();
}

#endif
