/* SPDX-License-Identifier: Apache-2.0 */

#include "tier_rt.h"

#include <stddef.h>
#include <stdint.h>

#include <zephyr/kernel.h>
#include <zephyr/spinlock.h>

#define TIER_RT_PERIOD_MS 1U
#define TIER_RT_DUPLICATE_DIVISOR UINT64_C(8)

#define TIER_RT_PID_INPUT_LIMIT INT32_C(8192)
#define TIER_RT_PID_INTEGRAL_LIMIT INT32_C(4096)
#define TIER_RT_PID_OUTPUT_LIMIT INT32_C(1024)
#define TIER_RT_PLANT_POSITION_LIMIT INT32_C(4096)
#define TIER_RT_PLANT_VELOCITY_LIMIT INT32_C(512)

BUILD_ASSERT(IS_ENABLED(CONFIG_ARM64),
             "tier_rt requires AArch64 CNTVCT/CNTFRQ access");
BUILD_ASSERT(CONFIG_SYS_CLOCK_TICKS_PER_SEC >= 10000,
             "tier_rt requires CONFIG_SYS_CLOCK_TICKS_PER_SEC >= 10000");

enum tier_rt_window_state {
  TIER_RT_WINDOW_IDLE = 0U,
  TIER_RT_WINDOW_ARMED,
  TIER_RT_WINDOW_RUNNING,
};

struct tier_rt_control_state {
  int32_t target;
  int32_t position;
  int32_t velocity;
  int32_t integral;
  int32_t previous_error;
  int32_t error;
  int32_t output;
  uint32_t steps;
  uint32_t checksum;
};

struct tier_rt_state {
  struct k_spinlock lock;
  struct k_timer timer;
  volatile uint32_t *evidence;
  struct tier_rt_control_state control;
  uint64_t cntfrq;
  uint64_t period_cycles;
  uint64_t duplicate_cycles;
  uint64_t begin_cycles;
  uint64_t release_cycles;
  uint64_t last_callback_cycles;
  uint32_t seed;
  uint32_t completed;
  uint32_t window_state;
  uint8_t initialized;
  uint8_t have_last_callback;
};

static struct tier_rt_state tier_rt;

static inline uint64_t tier_rt_read_cntvct(void) {
  uint64_t value;

  __asm__ volatile("mrs %0, cntvct_el0" : "=r"(value) : : "memory");
  return value;
}

static inline uint64_t tier_rt_read_cntfrq(void) {
  uint64_t value;

  __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(value) : : "memory");
  return value;
}

static inline void tier_rt_arm_barrier(void) {
  __asm__ volatile("dmb ish" : : : "memory");
}

static int32_t tier_rt_clamp_i32(int64_t value, int32_t minimum,
                                 int32_t maximum) {
  if (value > (int64_t)maximum) {
    return maximum;
  }
  if (value < (int64_t)minimum) {
    return minimum;
  }
  return (int32_t)value;
}

static uint32_t tier_rt_mix32(uint32_t value) {
  value ^= value >> 16;
  value *= UINT32_C(0x7feb352d);
  value ^= value >> 15;
  value *= UINT32_C(0x846ca68b);
  value ^= value >> 16;
  return value;
}

static uint32_t tier_rt_control_checksum(
    const struct tier_rt_control_state *control, uint32_t seed) {
  uint32_t checksum = tier_rt_mix32(seed ^ UINT32_C(0x6d2b79f5));

  checksum = tier_rt_mix32(checksum ^ control->steps);
  checksum = tier_rt_mix32(checksum ^ (uint32_t)control->target);
  checksum = tier_rt_mix32(checksum ^ (uint32_t)control->position);
  checksum = tier_rt_mix32(checksum ^ (uint32_t)control->velocity);
  checksum = tier_rt_mix32(checksum ^ (uint32_t)control->integral);
  checksum = tier_rt_mix32(checksum ^ (uint32_t)control->previous_error);
  checksum = tier_rt_mix32(checksum ^ (uint32_t)control->output);
  return checksum;
}

static void tier_rt_control_reset(uint32_t seed) {
  struct tier_rt_control_state *control = &tier_rt.control;
  uint32_t target_bits = tier_rt_mix32(seed ^ UINT32_C(0x1b873593));
  uint32_t position_bits = tier_rt_mix32(seed ^ UINT32_C(0x85ebca6b));

  control->target =
      (int32_t)(target_bits & UINT32_C(0x0fff)) - INT32_C(2048);
  control->position =
      (int32_t)(position_bits & UINT32_C(0x07ff)) - INT32_C(1024);
  control->velocity = 0;
  control->integral = 0;
  control->previous_error = 0;
  control->error = 0;
  control->output = 0;
  control->steps = 0U;
  control->checksum = tier_rt_control_checksum(control, seed);
}

static void tier_rt_control_step(void) {
  struct tier_rt_control_state *control = &tier_rt.control;
  int64_t error;
  int64_t integral;
  int64_t derivative;
  int64_t numerator;
  int32_t output;

  error = tier_rt_clamp_i32(
      (int64_t)control->target - (int64_t)control->position,
      -TIER_RT_PID_INPUT_LIMIT, TIER_RT_PID_INPUT_LIMIT);
  integral = tier_rt_clamp_i32(
      (int64_t)control->integral + error,
      -TIER_RT_PID_INTEGRAL_LIMIT, TIER_RT_PID_INTEGRAL_LIMIT);
  derivative = error - (int64_t)control->previous_error;
  numerator = INT64_C(24) * error +
              INT64_C(2) * integral +
              INT64_C(8) * derivative;
  output = tier_rt_clamp_i32(numerator / INT64_C(16),
                             -TIER_RT_PID_OUTPUT_LIMIT,
                             TIER_RT_PID_OUTPUT_LIMIT);

  control->error = (int32_t)error;
  control->integral = (int32_t)integral;
  control->previous_error = (int32_t)error;
  control->output = output;
  control->velocity = tier_rt_clamp_i32(
      (int64_t)control->velocity + (int64_t)output / INT64_C(8),
      -TIER_RT_PLANT_VELOCITY_LIMIT, TIER_RT_PLANT_VELOCITY_LIMIT);
  control->position = tier_rt_clamp_i32(
      (int64_t)control->position + (int64_t)control->velocity / INT64_C(8),
      -TIER_RT_PLANT_POSITION_LIMIT, TIER_RT_PLANT_POSITION_LIMIT);
  control->steps++;
  control->checksum = tier_rt_control_checksum(control, tier_rt.seed);
}

static volatile uint32_t *tier_rt_evidence_pointer(volatile void *bar2) {
  if (bar2 == NULL) {
    return NULL;
  }
  return (volatile uint32_t *)((volatile uint8_t *)bar2 +
                               (size_t)TIER_RT_EVIDENCE_OFFSET);
}

static void tier_rt_evidence_clear_locked(void) {
  volatile uint32_t *evidence = tier_rt.evidence;

  if (evidence == NULL) {
    return;
  }

  evidence[TIER_RT_EVIDENCE_READY] = 0U;
  tier_rt_arm_barrier();
  evidence[TIER_RT_EVIDENCE_SEED] = 0U;
  evidence[TIER_RT_EVIDENCE_COMPLETED] = 0U;
  evidence[TIER_RT_EVIDENCE_MISSED] = 0U;
  evidence[TIER_RT_EVIDENCE_CHECKSUM] = 0U;
  tier_rt_arm_barrier();
}

static void tier_rt_evidence_publish_locked(uint32_t completed,
                                            uint32_t missed) {
  volatile uint32_t *evidence = tier_rt.evidence;

  if (evidence == NULL) {
    return;
  }

  /* Publish all payload words before exposing ready=1 to the peer. */
  evidence[TIER_RT_EVIDENCE_READY] = 0U;
  tier_rt_arm_barrier();
  evidence[TIER_RT_EVIDENCE_SEED] = tier_rt.seed;
  evidence[TIER_RT_EVIDENCE_COMPLETED] = completed;
  evidence[TIER_RT_EVIDENCE_MISSED] = missed;
  evidence[TIER_RT_EVIDENCE_CHECKSUM] = tier_rt.control.checksum;
  tier_rt_arm_barrier();
  evidence[TIER_RT_EVIDENCE_READY] = 1U;
}

static uint32_t tier_rt_missed_count(uint64_t lateness_cycles) {
  uint64_t skipped_periods = lateness_cycles / tier_rt.period_cycles;

  if (skipped_periods >= (uint64_t)UINT32_MAX) {
    return UINT32_MAX;
  }
  return (uint32_t)skipped_periods + 1U;
}

static void tier_rt_fail_window_locked(uint32_t completed,
                                       uint64_t overdue_cycles) {
  tier_rt_evidence_publish_locked(completed,
                                  tier_rt_missed_count(overdue_cycles));
  tier_rt.window_state = TIER_RT_WINDOW_IDLE;
}

static void tier_rt_timer_expiry(struct k_timer *timer) {
  uint64_t now = tier_rt_read_cntvct();
  k_spinlock_key_t key;

  (void)timer;
  key = k_spin_lock(&tier_rt.lock);

  if (tier_rt.initialized == 0U) {
    k_spin_unlock(&tier_rt.lock, key);
    return;
  }

  /*
   * A delayed tickless ISR may drain several expired k_timer periods at the
   * same instant.  Suppress those catch-up invocations and never backfill.
   */
  if (tier_rt.have_last_callback != 0U &&
      (now - tier_rt.last_callback_cycles) < tier_rt.duplicate_cycles) {
    k_spin_unlock(&tier_rt.lock, key);
    return;
  }
  tier_rt.last_callback_cycles = now;
  tier_rt.have_last_callback = 1U;

  if (tier_rt.window_state == TIER_RT_WINDOW_ARMED) {
    uint64_t since_begin = now - tier_rt.begin_cycles;
    uint64_t deadline;
    uint64_t finished;

    /*
     * A first callback delayed past the initial 1 ms allowance invalidates the
     * window instead of anchoring a late callback as a fresh 1000-cycle run.
     */
    if (since_begin > tier_rt.period_cycles) {
      tier_rt_fail_window_locked(0U, since_begin - tier_rt.period_cycles);
      tier_rt_control_step();
      k_spin_unlock(&tier_rt.lock, key);
      return;
    }

    /* Anchor the absolute fixed grid at the first subsequent callback. */
    tier_rt.release_cycles = now;
    deadline = tier_rt.release_cycles + tier_rt.period_cycles;
    tier_rt.window_state = TIER_RT_WINDOW_RUNNING;
    tier_rt_control_step();
    finished = tier_rt_read_cntvct();
    if (finished > deadline) {
      tier_rt_fail_window_locked(0U, finished - deadline);
      k_spin_unlock(&tier_rt.lock, key);
      return;
    }

    tier_rt.completed = 1U;
    if (tier_rt.completed >= TIER_RT_TARGET_CYCLES) {
      tier_rt_evidence_publish_locked(tier_rt.completed, 0U);
      tier_rt.window_state = TIER_RT_WINDOW_IDLE;
      k_spin_unlock(&tier_rt.lock, key);
      return;
    }
    tier_rt.release_cycles = deadline;
    k_spin_unlock(&tier_rt.lock, key);
    return;
  }

  if (tier_rt.window_state == TIER_RT_WINDOW_RUNNING) {
    uint64_t deadline = tier_rt.release_cycles + tier_rt.period_cycles;
    uint64_t finished;

    if (now > deadline) {
      tier_rt_fail_window_locked(tier_rt.completed, now - deadline);
      tier_rt_control_step();
      k_spin_unlock(&tier_rt.lock, key);
      return;
    }

    tier_rt_control_step();
    finished = tier_rt_read_cntvct();
    if (finished > deadline) {
      tier_rt_fail_window_locked(tier_rt.completed, finished - deadline);
      k_spin_unlock(&tier_rt.lock, key);
      return;
    }

    tier_rt.completed++;
    if (tier_rt.completed >= TIER_RT_TARGET_CYCLES) {
      tier_rt_evidence_publish_locked(tier_rt.completed, 0U);
      tier_rt.window_state = TIER_RT_WINDOW_IDLE;
      k_spin_unlock(&tier_rt.lock, key);
      return;
    }
    tier_rt.release_cycles = deadline;
    k_spin_unlock(&tier_rt.lock, key);
    return;
  }

  /* Control remains free-running outside evidence windows. */
  tier_rt_control_step();
  k_spin_unlock(&tier_rt.lock, key);
}

void tier_rt_init(volatile void *bar2) {
  uint64_t frequency;
  uint64_t period_cycles;
  k_spinlock_key_t key;

  frequency = tier_rt_read_cntfrq();
  if (frequency == UINT64_C(0)) {
    frequency = (uint64_t)CONFIG_SYS_CLOCK_HW_CYCLES_PER_SEC;
  }
  if (frequency < UINT64_C(1000)) {
    frequency = UINT64_C(1000);
  }

  period_cycles = frequency / UINT64_C(1000);
  if (period_cycles == UINT64_C(0)) {
    period_cycles = UINT64_C(1);
  }

  key = k_spin_lock(&tier_rt.lock);
  if (tier_rt.initialized != 0U) {
    k_spin_unlock(&tier_rt.lock, key);
    return;
  }

  tier_rt.evidence = tier_rt_evidence_pointer(bar2);
  tier_rt.cntfrq = frequency;
  tier_rt.period_cycles = period_cycles;
  tier_rt.duplicate_cycles = period_cycles / TIER_RT_DUPLICATE_DIVISOR;
  if (tier_rt.duplicate_cycles == UINT64_C(0)) {
    tier_rt.duplicate_cycles = UINT64_C(1);
  }
  tier_rt.seed = 0U;
  tier_rt.completed = 0U;
  tier_rt.window_state = TIER_RT_WINDOW_IDLE;
  tier_rt.begin_cycles = UINT64_C(0);
  tier_rt.release_cycles = UINT64_C(0);
  tier_rt.last_callback_cycles = UINT64_C(0);
  tier_rt.have_last_callback = 0U;
  tier_rt_control_reset(0U);
  tier_rt_evidence_clear_locked();

  k_timer_init(&tier_rt.timer, tier_rt_timer_expiry, NULL);
  tier_rt.initialized = 1U;
  k_spin_unlock(&tier_rt.lock, key);

  k_timer_start(&tier_rt.timer, K_MSEC(TIER_RT_PERIOD_MS),
                K_MSEC(TIER_RT_PERIOD_MS));
}

void tier_rt_begin(uint32_t seed) {
  k_spinlock_key_t key = k_spin_lock(&tier_rt.lock);

  tier_rt.seed = seed;
  tier_rt.completed = 0U;
  tier_rt.window_state = TIER_RT_WINDOW_ARMED;
  tier_rt.begin_cycles = tier_rt_read_cntvct();
  tier_rt.release_cycles = UINT64_C(0);
  tier_rt.have_last_callback = 0U;
  tier_rt_control_reset(seed);
  tier_rt_evidence_clear_locked();
  k_spin_unlock(&tier_rt.lock, key);
}
