/* SPDX-License-Identifier: Apache-2.0 */

#define _GNU_SOURCE

#include "tier_bg.h"

#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define TIER_BG_JOB_COUNT 100U
#define TIER_BG_JOB_PERIOD_MS 10U
#define TIER_BG_SAMPLES_PER_JOB 32768U
#define TIER_BG_SLOT_COUNT 16U
#define TIER_BG_GENERATION_MASK UINT32_C(0x00ffffff)
#define TIER_BG_SLOT_MASK UINT32_C(0x000000ff)
#define TIER_BG_THREAD_STACK_BYTES (128U * 1024U)
#define TIER_BG_NS_PER_SECOND UINT64_C(1000000000)
#define TIER_BG_IDLE_BACKOFF_NS 10000000L

enum tier_bg_service_result {
  TIER_BG_SERVICE_DONE = 0,
  TIER_BG_SERVICE_RETRY = 1,
};

/*
 * Each generation gets a slot until its worker releases the busy flag.  This
 * keeps a newly started tier from resetting storage still owned by an old
 * generation, even if the next tier begins after an early stop.
 */
struct tier_bg_slot {
  _Atomic uint32_t generation;
  _Atomic uint32_t busy;
  _Atomic uint64_t start_cycles;
  _Atomic uint64_t frequency;
  _Atomic uint32_t seed;
  _Atomic uint64_t snapshot;
};

static struct tier_bg_slot g_tier_bg_slots[TIER_BG_SLOT_COUNT];
static _Atomic uint32_t g_tier_bg_active;
static _Atomic uint32_t g_tier_bg_next_generation;
static pthread_once_t g_tier_bg_once = PTHREAD_ONCE_INIT;
static int g_tier_bg_init_result;

/* Reflected CRC-32/IEEE nibble table for polynomial 0xedb88320. */
static const uint32_t g_tier_bg_crc32_nibble[16] = {
    UINT32_C(0x00000000), UINT32_C(0x1db71064), UINT32_C(0x3b6e20c8),
    UINT32_C(0x26d930ac), UINT32_C(0x76dc4190), UINT32_C(0x6b6b51f4),
    UINT32_C(0x4db26158), UINT32_C(0x5005713c), UINT32_C(0xedb88320),
    UINT32_C(0xf00f9344), UINT32_C(0xd6d6a3e8), UINT32_C(0xcb61b38c),
    UINT32_C(0x9b64c2b0), UINT32_C(0x86d3d2d4), UINT32_C(0xa00ae278),
    UINT32_C(0xbdbdf21c),
};

_Static_assert(TIER_BG_SLOT_COUNT <= 256U,
               "slot index must fit the dispatch word");

static inline uint64_t tier_bg_read_cntvct(void) {
  uint64_t value;

  __asm__ volatile("mrs %0, cntvct_el0" : "=r"(value) : : "memory");
  return value;
}

static inline uint32_t tier_bg_mix32(uint32_t value) {
  value ^= value >> 16U;
  value *= UINT32_C(0x7feb352d);
  value ^= value >> 15U;
  value *= UINT32_C(0x846ca68b);
  value ^= value >> 16U;
  return value;
}

static inline uint32_t tier_bg_rotl5(uint32_t value) {
  return (value << 5U) | (value >> 27U);
}

static inline uint32_t tier_bg_job_seed(uint32_t seed, uint32_t job_index) {
  return tier_bg_mix32(seed ^
                       ((job_index + 1U) * UINT32_C(0x9e3779b9)));
}

static inline uint32_t tier_bg_initial_checksum(uint32_t seed) {
  return UINT32_C(0x13579bdf) ^
         tier_bg_mix32(seed ^ UINT32_C(0xa5a55a5a));
}

static inline uint32_t tier_bg_next_checksum(uint32_t seed,
                                             uint32_t job_index,
                                             uint32_t checksum,
                                             uint32_t job_checksum) {
  uint32_t mixed = checksum ^ job_checksum;

  mixed = tier_bg_rotl5(mixed) + job_checksum;
  mixed ^= (job_index + 1U) * UINT32_C(0x9e3779b9);
  mixed ^= seed;
  return tier_bg_mix32(mixed);
}

static inline uint32_t tier_bg_xorshift32(uint32_t state) {
  state ^= state << 13U;
  state ^= state >> 17U;
  state ^= state << 5U;
  return state;
}

static inline uint32_t tier_bg_crc32_byte(uint32_t crc, uint32_t byte) {
  crc ^= byte;
  crc = (crc >> 4U) ^
        g_tier_bg_crc32_nibble[crc & UINT32_C(0x0f)];
  crc = (crc >> 4U) ^
        g_tier_bg_crc32_nibble[crc & UINT32_C(0x0f)];
  return crc;
}

/*
 * One job consumes 32768 deterministic 16-bit industrial samples.  Samples
 * combine a deterministic ramp with xorshift32 jitter, pass through a Q8
 * alpha=1/16 low-pass filter, and are aggregated into sum/min/max and a
 * CRC-32/IEEE over the filtered 16-bit values.  The returned checksum folds
 * the seed, job index, aggregate, and CRC, so it cannot be optimized away and
 * is reproducible for the same (seed, job_index).
 */
static __attribute__((noinline)) uint32_t
tier_bg_compute_job(uint32_t seed, uint32_t job_index) {
  const uint32_t job_phase =
      (job_index * UINT32_C(997)) & UINT32_C(0xffff);
  uint32_t state = tier_bg_job_seed(seed, job_index);
  uint32_t filter_q8 = UINT32_C(32768) << 8U;
  uint64_t sum = 0U;
  uint32_t minimum = UINT32_MAX;
  uint32_t maximum = 0U;
  uint32_t crc = UINT32_MAX;

  if (state == 0U) {
    state = UINT32_C(0x6d2b79f5);
  }

  for (uint32_t sample_index = 0U;
       sample_index < TIER_BG_SAMPLES_PER_JOB; sample_index++) {
    uint32_t noise;
    uint32_t waveform;
    int32_t jitter;
    int32_t centered;
    uint32_t raw;
    uint32_t filtered;

    state = tier_bg_xorshift32(state);
    noise = state >> 16U;
    waveform =
        (job_phase + sample_index * UINT32_C(37)) & UINT32_C(0xffff);
    jitter = (int32_t)(noise & UINT32_C(0x0fff)) - INT32_C(2048);
    centered = (int32_t)waveform + jitter;
    if (centered < 0) {
      raw = 0U;
    } else if (centered > INT32_C(65535)) {
      raw = UINT32_C(65535);
    } else {
      raw = (uint32_t)centered;
    }

    filter_q8 = (filter_q8 * UINT32_C(15) + (raw << 8U)) >> 4U;
    filtered = (filter_q8 + UINT32_C(0x80)) >> 8U;

    sum += filtered;
    if (filtered < minimum) {
      minimum = filtered;
    }
    if (filtered > maximum) {
      maximum = filtered;
    }
    crc = tier_bg_crc32_byte(crc, filtered & UINT32_C(0xff));
    crc = tier_bg_crc32_byte(crc, (filtered >> 8U) & UINT32_C(0xff));
  }

  {
    uint32_t mean = (uint32_t)(sum / TIER_BG_SAMPLES_PER_JOB);
    uint32_t folded_sum = (uint32_t)sum ^ (uint32_t)(sum >> 32U);
    uint32_t aggregate =
        mean ^ folded_sum ^
        ((minimum & UINT32_C(0xffff)) << 16U) ^ maximum;
    uint32_t job_seed = tier_bg_job_seed(seed, job_index);
    uint32_t sample_crc = ~crc;

    return tier_bg_mix32(sample_crc ^ aggregate ^ job_seed ^
                         (job_index * UINT32_C(0x85ebca6b)));
  }
}

static inline uint64_t tier_bg_pack_snapshot(uint32_t completed,
                                             uint32_t checksum) {
  return ((uint64_t)checksum << 32U) | (uint64_t)completed;
}

static inline uint64_t tier_bg_add_cycles(uint64_t base, uint64_t delta) {
  if (base > UINT64_MAX - delta) {
    return UINT64_MAX;
  }
  return base + delta;
}

static inline uint64_t tier_bg_cycles_for_ms(uint64_t frequency,
                                             uint32_t milliseconds) {
  return (frequency / UINT64_C(1000)) * (uint64_t)milliseconds +
         (((frequency % UINT64_C(1000)) * (uint64_t)milliseconds) /
          UINT64_C(1000));
}

static inline uint64_t tier_bg_cycles_to_ns(uint64_t cycles,
                                            uint64_t frequency) {
  uint64_t seconds;
  uint64_t remainder;

  if (frequency == 0U) {
    return 0U;
  }
  seconds = cycles / frequency;
  remainder = cycles - seconds * frequency;
  return seconds * TIER_BG_NS_PER_SECOND +
         (remainder * TIER_BG_NS_PER_SECOND) / frequency;
}

static int tier_bg_futex_wait(uint32_t expected,
                              const struct timespec *timeout) {
  return (int)syscall(SYS_futex, (void *)&g_tier_bg_active,
                      FUTEX_WAIT_PRIVATE, expected, timeout, NULL, 0);
}

static void tier_bg_futex_wake(void) {
  (void)syscall(SYS_futex, (void *)&g_tier_bg_active, FUTEX_WAKE_PRIVATE, 1,
                NULL, NULL, 0);
}

static void tier_bg_idle_backoff(void) {
  const struct timespec delay = {0, TIER_BG_IDLE_BACKOFF_NS};

  (void)nanosleep(&delay, NULL);
}

static void tier_bg_wait_new_dispatch(uint32_t dispatch) {
  for (;;) {
    uint32_t current =
        atomic_load_explicit(&g_tier_bg_active, memory_order_acquire);
    int result;

    if (current != dispatch) {
      return;
    }
    errno = 0;
    result = tier_bg_futex_wait(dispatch, NULL);
    current =
        atomic_load_explicit(&g_tier_bg_active, memory_order_acquire);
    if (current != dispatch) {
      return;
    }
    if (result != 0 && errno != EAGAIN && errno != EINTR) {
      tier_bg_idle_backoff();
    }
  }
}

static void tier_bg_wait_cycles(uint32_t dispatch, uint64_t cycles,
                                uint64_t frequency) {
  struct timespec timeout;
  uint64_t nanoseconds;
  int result;

  if (cycles == 0U) {
    return;
  }
  nanoseconds = tier_bg_cycles_to_ns(cycles, frequency);
  if (nanoseconds == 0U) {
    nanoseconds = 1U;
  }
  timeout.tv_sec = (time_t)(nanoseconds / TIER_BG_NS_PER_SECOND);
  timeout.tv_nsec =
      (long)(nanoseconds % TIER_BG_NS_PER_SECOND);

  errno = 0;
  result = tier_bg_futex_wait(dispatch, &timeout);
  if (result != 0 && errno != EAGAIN && errno != EINTR &&
      errno != ETIMEDOUT) {
    (void)nanosleep(&timeout, NULL);
  }
}

static void tier_bg_apply_worker_placement(void) {
  const struct sched_param normal = {.sched_priority = 0};
  cpu_set_t cpu0;

  /*
   * The creator also supplies explicit attributes, but repeat the downgrade
   * and affinity on the worker itself so it never inherits FIFO scheduling
   * or another CPU mask.
   */
  (void)pthread_setschedparam(pthread_self(), SCHED_OTHER, &normal);
  CPU_ZERO(&cpu0);
  CPU_SET(0, &cpu0);
  (void)pthread_setaffinity_np(pthread_self(), sizeof(cpu0), &cpu0);
}

static int tier_bg_service_dispatch(uint32_t dispatch) {
  uint32_t generation = dispatch >> 8U;
  uint32_t slot_index = dispatch & TIER_BG_SLOT_MASK;
  struct tier_bg_slot *slot;
  uint64_t start_cycles;
  uint64_t frequency;
  uint64_t window_end;
  uint64_t snapshot;
  uint32_t seed;
  uint32_t completed;
  uint32_t checksum;
  uint32_t expected = 0U;

  if (generation == 0U || slot_index >= TIER_BG_SLOT_COUNT) {
    return TIER_BG_SERVICE_DONE;
  }
  slot = &g_tier_bg_slots[slot_index];
  if (!atomic_compare_exchange_strong_explicit(
          &slot->busy, &expected, 1U, memory_order_acquire,
          memory_order_relaxed)) {
    return TIER_BG_SERVICE_RETRY;
  }

  if (atomic_load_explicit(&g_tier_bg_active, memory_order_acquire) !=
      dispatch) {
    atomic_store_explicit(&slot->busy, 0U, memory_order_release);
    return TIER_BG_SERVICE_DONE;
  }
  if (atomic_load_explicit(&slot->generation, memory_order_acquire) !=
      generation) {
    atomic_store_explicit(&slot->busy, 0U, memory_order_release);
    return TIER_BG_SERVICE_RETRY;
  }

  start_cycles =
      atomic_load_explicit(&slot->start_cycles, memory_order_relaxed);
  frequency =
      atomic_load_explicit(&slot->frequency, memory_order_relaxed);
  seed = atomic_load_explicit(&slot->seed, memory_order_relaxed);
  snapshot =
      atomic_load_explicit(&slot->snapshot, memory_order_acquire);
  completed = (uint32_t)snapshot;
  checksum = (uint32_t)(snapshot >> 32U);

  if (frequency == 0U || completed >= TIER_BG_JOB_COUNT) {
    atomic_store_explicit(&slot->busy, 0U, memory_order_release);
    return TIER_BG_SERVICE_DONE;
  }

  window_end = tier_bg_add_cycles(start_cycles, frequency);
  while (completed < TIER_BG_JOB_COUNT) {
    uint64_t now;
    uint64_t due;
    uint64_t committed_at;
    uint32_t job_checksum;
    uint32_t next_completed;
    uint32_t next_checksum;

    if (atomic_load_explicit(&g_tier_bg_active, memory_order_acquire) !=
            dispatch ||
        atomic_load_explicit(&slot->generation, memory_order_acquire) !=
            generation) {
      break;
    }

    now = tier_bg_read_cntvct();
    if (now < start_cycles) {
      tier_bg_wait_cycles(dispatch, start_cycles - now, frequency);
      continue;
    }
    if (now >= window_end) {
      break;
    }

    due = tier_bg_add_cycles(
        start_cycles,
        tier_bg_cycles_for_ms(frequency,
                              completed * TIER_BG_JOB_PERIOD_MS));
    if (now < due) {
      tier_bg_wait_cycles(dispatch, due - now, frequency);
      continue;
    }

    job_checksum = tier_bg_compute_job(seed, completed);
    committed_at = tier_bg_read_cntvct();
    if (committed_at >= window_end ||
        atomic_load_explicit(&g_tier_bg_active, memory_order_acquire) !=
            dispatch ||
        atomic_load_explicit(&slot->generation, memory_order_acquire) !=
            generation) {
      break;
    }

    next_completed = completed + 1U;
    next_checksum =
        tier_bg_next_checksum(seed, completed, checksum, job_checksum);
    atomic_store_explicit(
        &slot->snapshot,
        tier_bg_pack_snapshot(next_completed, next_checksum),
        memory_order_release);
    completed = next_completed;
    checksum = next_checksum;
  }

  atomic_store_explicit(&slot->busy, 0U, memory_order_release);
  return TIER_BG_SERVICE_DONE;
}

static void *tier_bg_worker_main(void *argument) {
  uint32_t retired_dispatch = 0U;

  (void)argument;
  tier_bg_apply_worker_placement();

  for (;;) {
    uint32_t dispatch =
        atomic_load_explicit(&g_tier_bg_active, memory_order_acquire);

    if (dispatch == 0U || dispatch == retired_dispatch) {
      tier_bg_wait_new_dispatch(dispatch);
      continue;
    }
    if (tier_bg_service_dispatch(dispatch) == TIER_BG_SERVICE_RETRY) {
      tier_bg_idle_backoff();
    } else {
      retired_dispatch = dispatch;
    }
  }
}

static int tier_bg_create_worker(void) {
  pthread_attr_t attributes;
  struct sched_param normal;
  cpu_set_t cpu0;
  pthread_t thread;
  int result;

  result = pthread_attr_init(&attributes);
  if (result != 0) {
    return result;
  }

  normal.sched_priority = 0;
  result = pthread_attr_setdetachstate(&attributes,
                                       PTHREAD_CREATE_DETACHED);
  if (result == 0) {
    result =
        pthread_attr_setstacksize(&attributes, TIER_BG_THREAD_STACK_BYTES);
  }
  if (result == 0) {
    result = pthread_attr_setschedpolicy(&attributes, SCHED_OTHER);
  }
  if (result == 0) {
    result = pthread_attr_setschedparam(&attributes, &normal);
  }
  if (result == 0) {
    result =
        pthread_attr_setinheritsched(&attributes, PTHREAD_EXPLICIT_SCHED);
  }
  if (result == 0) {
    CPU_ZERO(&cpu0);
    CPU_SET(0, &cpu0);
    result = pthread_attr_setaffinity_np(&attributes, sizeof(cpu0), &cpu0);
  }
  if (result == 0) {
    result = pthread_create(&thread, &attributes, tier_bg_worker_main, NULL);
  }
  (void)pthread_attr_destroy(&attributes);
  return result;
}

static void tier_bg_init_once(void) {
  int result = tier_bg_create_worker();

  g_tier_bg_init_result = result == 0 ? 0 : -result;
}

int tier_bg_init(void) {
  int result = pthread_once(&g_tier_bg_once, tier_bg_init_once);

  if (result != 0) {
    return -result;
  }
  return g_tier_bg_init_result;
}

void tier_bg_begin(uint64_t start_cycles, uint64_t frequency,
                   uint32_t seed) {
  uint32_t raw_generation =
      atomic_fetch_add_explicit(&g_tier_bg_next_generation, 1U,
                                memory_order_relaxed) +
      1U;
  uint32_t generation = raw_generation & TIER_BG_GENERATION_MASK;
  uint32_t active =
      atomic_load_explicit(&g_tier_bg_active, memory_order_acquire);
  uint32_t active_slot = active & TIER_BG_SLOT_MASK;
  uint32_t preferred;
  uint32_t chosen;
  uint32_t dispatch;
  struct tier_bg_slot *slot;

  if (generation == 0U) {
    generation = 1U;
  }
  preferred = (generation - 1U) % TIER_BG_SLOT_COUNT;
  chosen = preferred;
  for (uint32_t offset = 0U; offset < TIER_BG_SLOT_COUNT; offset++) {
    uint32_t candidate =
        (preferred + offset) % TIER_BG_SLOT_COUNT;

    if (active != 0U && candidate == active_slot) {
      continue;
    }
    if (atomic_load_explicit(&g_tier_bg_slots[candidate].busy,
                             memory_order_acquire) == 0U) {
      chosen = candidate;
      break;
    }
  }

  slot = &g_tier_bg_slots[chosen];
  atomic_store_explicit(&slot->generation, 0U, memory_order_release);
  atomic_store_explicit(
      &slot->snapshot,
      tier_bg_pack_snapshot(0U, tier_bg_initial_checksum(seed)),
      memory_order_relaxed);
  atomic_store_explicit(&slot->start_cycles, start_cycles,
                        memory_order_relaxed);
  atomic_store_explicit(&slot->frequency, frequency, memory_order_relaxed);
  atomic_store_explicit(&slot->seed, seed, memory_order_relaxed);
  atomic_store_explicit(&slot->generation, generation, memory_order_release);

  dispatch = (generation << 8U) | chosen;
  atomic_store_explicit(&g_tier_bg_active, dispatch, memory_order_release);
  tier_bg_futex_wake();
}

void tier_bg_read(uint32_t *completed, uint32_t *checksum) {
  uint32_t dispatch =
      atomic_load_explicit(&g_tier_bg_active, memory_order_acquire);
  uint32_t completed_value = 0U;
  uint32_t checksum_value = 0U;

  if (dispatch != 0U) {
    uint32_t slot_index = dispatch & TIER_BG_SLOT_MASK;

    if (slot_index < TIER_BG_SLOT_COUNT) {
      uint64_t snapshot = atomic_load_explicit(
          &g_tier_bg_slots[slot_index].snapshot, memory_order_acquire);

      completed_value = (uint32_t)snapshot;
      checksum_value = (uint32_t)(snapshot >> 32U);
    }
  }

  if (completed != NULL) {
    *completed = completed_value;
  }
  if (checksum != NULL) {
    *checksum = checksum_value;
  }
}
