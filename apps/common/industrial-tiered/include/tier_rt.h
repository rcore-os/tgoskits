/* SPDX-License-Identifier: Apache-2.0 */

#ifndef TGOS_INDUSTRIAL_TIERED_RT_H_
#define TGOS_INDUSTRIAL_TIERED_RT_H_

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define TIER_RT_EVIDENCE_OFFSET UINT32_C(0x2000)
#define TIER_RT_EVIDENCE_WORDS 5U
#define TIER_RT_TARGET_CYCLES 1000U

enum tier_rt_evidence_word {
  TIER_RT_EVIDENCE_READY = 0,
  TIER_RT_EVIDENCE_SEED = 1,
  TIER_RT_EVIDENCE_COMPLETED = 2,
  TIER_RT_EVIDENCE_MISSED = 3,
  TIER_RT_EVIDENCE_CHECKSUM = 4,
};

/*
 * Bind the Zephyr real-time control engine to the mapped IVSHMEM BAR2.
 * Must be called once from the main thread before IVSHMEM servicing starts.
 */
void tier_rt_init(volatile void *bar2);

/*
 * Reset the current 1000-cycle evidence window, including a previously failed
 * window, and wait for the first subsequent periodic callback.
 */
void tier_rt_begin(uint32_t seed);

#ifdef __cplusplus
}
#endif

#endif /* TGOS_INDUSTRIAL_TIERED_RT_H_ */
