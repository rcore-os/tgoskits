/* SPDX-License-Identifier: Apache-2.0 */

#ifndef TGOS_INDUSTRIAL_TIERED_TIER_BG_H_
#define TGOS_INDUSTRIAL_TIERED_TIER_BG_H_

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/*
 * Fixed background workload for the industrial-tiered benchmark.
 *
 * A singleton detached SCHED_OTHER pthread runs on CPU0, the same CPU as the
 * OpenPLC scan thread.  Each 1 s tier releases 100 jobs at 10 ms intervals.
 * Job i (0 <= i < 100) is due at start_cycles + i * 10 ms and the tier window
 * is [start_cycles, start_cycles + frequency).  Jobs may catch up inside the
 * window, but never run before their release time or commit after the window.
 */

/*
 * Create the background worker exactly once.  Returns 0 on success or a
 * negative errno-style value if thread creation or CPU0 placement fails.
 */
int tier_bg_init(void);

/*
 * Start a new tier using the raw Linux cntvct count at the tier start and the
 * cntfrq rate in Hz.  This atomically invalidates work from the previous tier,
 * resets completed to 0, and publishes a seed-derived initial checksum.
 *
 * The caller owns the 150 ms inter-tier settle after an early stop; calling
 * this function resets the new generation on entry so old work cannot commit
 * into it.
 */
void tier_bg_begin(uint64_t start_cycles, uint64_t frequency, uint32_t seed);

/*
 * Read a non-blocking, internally consistent snapshot.  completed is in
 * [0, 100] and checksum is the cumulative tier checksum.  Either output
 * pointer may be NULL.  Before the first tier, both values are 0.
 */
void tier_bg_read(uint32_t *completed, uint32_t *checksum);

#ifdef __cplusplus
}
#endif

#endif /* TGOS_INDUSTRIAL_TIERED_TIER_BG_H_ */
