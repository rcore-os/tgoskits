/* SPDX-License-Identifier: Apache-2.0 */

/*
 * Shared industrial-tiered benchmark engine.
 *
 * Linux object build parameters:
 *   aarch64-linux-gnu-gcc -fPIC -O2 \
 *     -Iapps/common/industrial-tiered/include \
 *     -c apps/common/industrial-tiered/loop.c -o loop.o
 *
 * On Linux, main.o and loop.o are linked into the OpenPLC program shared
 * object without main().  bench_scan() runs on the OpenPLC 10 ms task thread
 * and calls bench_pid(), which is supplied with C linkage by the compiled ST
 * application.  On Zephyr, the same source provides the real-time device side
 * entered through industrial_tiered_run().
 */

#include "loop.h"

#include <stddef.h>
#include <stdint.h>

#if defined(__ZEPHYR__)
#include <zephyr/kernel.h>
#include "tier_rt.h"
#else
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include "tier_bg.h"
#endif

#define OPENPLC_NS_PER_SECOND UINT64_C(1000000000)
#define OPENPLC_PERIOD_MS 10U
#define OPENPLC_PERIODS 100U
#define OPENPLC_REPEATS 3U
#define OPENPLC_SETTLE_MS 150U
#define OPENPLC_BASE_BATCH 1U
#define OPENPLC_MAX_BATCH 32768U
#define OPENPLC_RT_PERIOD_US 1000U
#define OPENPLC_RT_REQUIRED 1000U
#define OPENPLC_BG_REQUIRED 100U
#define OPENPLC_BG_SAMPLES 32768U

#define OPENPLC_START_TIMEOUT_NS UINT64_C(60000000000)
#define OPENPLC_COMMAND_TIMEOUT_NS UINT64_C(5000000000)
#define OPENPLC_DONE_TIMEOUT_NS UINT64_C(50000000)
#define OPENPLC_CLEANUP_TIMEOUT_NS UINT64_C(2000000000)
#define OPENPLC_CLEANUP_SYNC_NS UINT64_C(2000000)
#define OPENPLC_MIN_STABLE_DURATION_NS UINT32_C(999999000)

#define OPENPLC_BAR_BYTES UINT32_C(0x40000)
#define OPENPLC_REGION_BYTES UINT32_C(0x10000)
#define OPENPLC_ZEPHYR_REGION_OFFSET UINT32_C(0x1000)
#define OPENPLC_LINUX_REGION_OFFSET UINT32_C(0x11000)
#define OPENPLC_RT_EVIDENCE_OFFSET UINT32_C(0x2000)
#define OPENPLC_RT_EVIDENCE_WORDS 5U
#define OPENPLC_RT_EVIDENCE_READY 1U
#define OPENPLC_EVIDENCE_POLLS 2U

#define OPENPLC_WIRE_MAGIC UINT32_C(0x344c4f49)
#define OPENPLC_WIRE_VERSION 4U
#define OPENPLC_FRAME_BYTES 64U

#define OPENPLC_PID_INPUT_LIMIT INT32_C(8192)
#define OPENPLC_PID_INTEGRAL_LIMIT INT32_C(4096)
#define OPENPLC_PID_OUTPUT_LIMIT INT32_C(1024)
#define OPENPLC_DEVICE_POSITION_LIMIT INT32_C(4096)
#define OPENPLC_DEVICE_VELOCITY_LIMIT INT32_C(512)

enum openplc_phase {
  OPENPLC_PHASE_CLOSED = 0U,
};

enum openplc_wire_type {
  OPENPLC_TYPE_HELLO = 1U,
  OPENPLC_TYPE_READY = 2U,
  OPENPLC_TYPE_SAMPLE = 3U,
  OPENPLC_TYPE_SAMPLE_ACK = 4U,
  OPENPLC_TYPE_UPDATE = 5U,
  OPENPLC_TYPE_UPDATE_ACK = 6U,
  OPENPLC_TYPE_DONE = 13U,
  OPENPLC_TYPE_DONE_ACK = 14U,
};

enum openplc_status {
  OPENPLC_STATUS_OK = 0,
  OPENPLC_STATUS_CONTEXT = 1,
  OPENPLC_STATUS_STATE = 2,
  OPENPLC_STATUS_PID = 3,
  OPENPLC_STATUS_ECHO = 4,
};

enum openplc_error {
  OPENPLC_OK = 0,
  OPENPLC_ERR_ARGUMENT = -1,
  OPENPLC_ERR_TIMER = -2,
  OPENPLC_ERR_TIMEOUT = -3,
  OPENPLC_ERR_PROTOCOL = -4,
  OPENPLC_ERR_CHECKSUM = -5,
  OPENPLC_ERR_CONTROL = -6,
  OPENPLC_ERR_SEARCH = -7,
};

struct openplc_frame_fields {
  uint32_t magic;
  uint16_t version;
  uint8_t type;
  uint8_t phase;
  uint64_t seq;
  uint32_t seed;
  uint32_t aux;
  uint16_t batch;
  uint16_t index;
  uint16_t period;
  uint8_t repeat;
  uint8_t reserved;
  uint32_t value[7];
  uint32_t checksum;
};

union openplc_frame {
  struct openplc_frame_fields fields;
  uint64_t words[8];
};

/*
 * Each writer owns one slot in its own 64 KiB BAR2 region.  The sequence word
 * and payload are cache-line separated; only the owning writer updates the
 * sequence, and the peer reads it with acquire semantics.
 */
struct openplc_slot {
  uint64_t publish_seq;
  uint64_t reserved[7];
  uint64_t frame[8];
};

struct openplc_io {
  volatile struct openplc_slot *tx;
  const volatile struct openplc_slot *rx;
  uint64_t frequency;
  uint64_t tx_seq;
  uint64_t rx_seq;
};

struct openplc_result {
  uint32_t expected;
  uint32_t completed;
  uint32_t effective;
  uint32_t overruns;
  uint32_t incorrect;
  uint32_t dropped;
  uint32_t protocol;
  uint32_t late_ns;
  uint32_t duration_ns;
  uint32_t checksum;
  uint32_t rt_completed;
  uint32_t rt_missed;
  uint32_t rt_state;
  uint32_t bg_completed;
  uint32_t bg_checksum;
  uint8_t consistent;
  uint8_t stable;
};

_Static_assert(OPENPLC_ZEPHYR_REGION_OFFSET + OPENPLC_REGION_BYTES ==
                   OPENPLC_LINUX_REGION_OFFSET,
               "writer regions must be adjacent");
_Static_assert(OPENPLC_LINUX_REGION_OFFSET + OPENPLC_REGION_BYTES <=
                   OPENPLC_BAR_BYTES,
               "writer regions must fit inside a 256 KiB BAR2");
_Static_assert(sizeof(struct openplc_frame_fields) == OPENPLC_FRAME_BYTES,
               "protocol frame must be exactly 64 bytes");
_Static_assert(sizeof(union openplc_frame) == OPENPLC_FRAME_BYTES,
               "protocol frame union must be exactly 64 bytes");
_Static_assert(offsetof(struct openplc_frame_fields, checksum) == 60U,
               "frame checksum must be the last four bytes");
_Static_assert(sizeof(struct openplc_slot) <= OPENPLC_REGION_BYTES,
               "slot must fit inside its writer region");
_Static_assert(offsetof(struct openplc_slot, frame) == 64U,
               "slot frame must start on a separate cache line");
_Static_assert(OPENPLC_MAX_BATCH <= UINT16_MAX,
               "batch size must fit the wire field");
_Static_assert(OPENPLC_PERIODS <= UINT16_MAX,
               "period count must fit the wire field");
_Static_assert(OPENPLC_MAX_BATCH * OPENPLC_PERIODS <= UINT32_MAX,
               "closed transaction count must fit the result frame");
_Static_assert(OPENPLC_RT_EVIDENCE_OFFSET >=
                   OPENPLC_ZEPHYR_REGION_OFFSET + sizeof(struct openplc_slot),
               "RT evidence must follow the Zephyr control slot");
_Static_assert(OPENPLC_RT_EVIDENCE_OFFSET +
                       OPENPLC_RT_EVIDENCE_WORDS * sizeof(uint32_t) <=
                   OPENPLC_LINUX_REGION_OFFSET,
               "RT evidence must not overlap the Linux control slot");

static int openplc_streq(const char *left, const char *right) {
  if (left == NULL || right == NULL) {
    return 0;
  }
  while (*left != '\0' && *left == *right) {
    left++;
    right++;
  }
  return *left == *right;
}

static int openplc_backend_valid(const char *backend) {
  return openplc_streq(backend, "kvm") || openplc_streq(backend, "axvisor");
}

static const char *openplc_error_reason(int error) {
  switch (error) {
  case OPENPLC_ERR_ARGUMENT:
    return "arguments";
  case OPENPLC_ERR_TIMER:
    return "timer";
  case OPENPLC_ERR_TIMEOUT:
    return "timeout";
  case OPENPLC_ERR_PROTOCOL:
    return "protocol";
  case OPENPLC_ERR_CHECKSUM:
    return "checksum";
  case OPENPLC_ERR_CONTROL:
    return "control";
  case OPENPLC_ERR_SEARCH:
    return "unconverged";
  default:
    return "internal";
  }
}

static inline uint64_t openplc_read_cntvct(void) {
  uint64_t value;

  __asm__ volatile("mrs %0, cntvct_el0" : "=r"(value) : : "memory");
  return value;
}

static inline uint64_t openplc_read_cntfrq(void) {
  uint64_t value;

  __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(value) : : "memory");
  return value;
}

static inline void openplc_memory_barrier(void) {
  __asm__ volatile("dmb ish" : : : "memory");
}

static inline void openplc_store_release_u64(volatile uint64_t *address,
                                             uint64_t value) {
  __asm__ volatile("stlr %1, [%0]"
                   :
                   : "r"(address), "r"(value)
                   : "memory");
}

static inline uint64_t openplc_load_acquire_u64(
    const volatile uint64_t *address) {
  uint64_t value;

  __asm__ volatile("ldar %0, [%1]"
                   : "=r"(value)
                   : "r"(address)
                   : "memory");
  return value;
}

static uint64_t openplc_cycles_for_ns(uint64_t frequency, uint64_t nanoseconds) {
  uint64_t seconds = nanoseconds / OPENPLC_NS_PER_SECOND;
  uint64_t remainder = nanoseconds % OPENPLC_NS_PER_SECOND;

  return frequency * seconds +
         (frequency * remainder) / OPENPLC_NS_PER_SECOND;
}

#if !defined(__ZEPHYR__)
static uint64_t openplc_cycles_for_ms(uint64_t frequency, uint32_t milliseconds) {
  return (frequency * (uint64_t)milliseconds) / UINT64_C(1000);
}
#endif

static uint64_t openplc_add_cycles(uint64_t base, uint64_t delta) {
  if (base > UINT64_MAX - delta) {
    return UINT64_MAX;
  }
  return base + delta;
}

#if !defined(__ZEPHYR__)
static uint64_t openplc_cycles_to_ns(uint64_t cycles, uint64_t frequency) {
  uint64_t seconds = cycles / frequency;
  uint64_t remainder = cycles - seconds * frequency;

  return seconds * OPENPLC_NS_PER_SECOND +
         (remainder * OPENPLC_NS_PER_SECOND) / frequency;
}

static uint32_t openplc_duration_ns(uint64_t start, uint64_t end,
                                    uint64_t frequency) {
  uint64_t duration;

  if (frequency == 0U || end <= start) {
    return 0U;
  }
  duration = openplc_cycles_to_ns(end - start, frequency);
  return duration > UINT32_MAX ? UINT32_MAX : (uint32_t)duration;
}

static uint32_t openplc_late_ns(uint64_t now, uint64_t deadline,
                                uint64_t frequency) {
  uint64_t late;

  if (frequency == 0U || now <= deadline) {
    return 0U;
  }
  late = openplc_cycles_to_ns(now - deadline, frequency);
  return late > UINT32_MAX ? UINT32_MAX : (uint32_t)late;
}
#endif

#if defined(__ZEPHYR__)
static int32_t openplc_clamp_i32(int64_t value, int32_t minimum,
                                 int32_t maximum) {
  if (value > (int64_t)maximum) {
    return maximum;
  }
  if (value < (int64_t)minimum) {
    return minimum;
  }
  return (int32_t)value;
}
#endif

static int openplc_i32_in_range(int32_t value, int32_t minimum,
                                int32_t maximum) {
  return value >= minimum && value <= maximum;
}

static void openplc_frame_zero(union openplc_frame *frame) {
  for (uint32_t word = 0U; word < 8U; word++) {
    frame->words[word] = 0U;
  }
}

static void openplc_frame_init(union openplc_frame *frame, uint32_t type,
                               uint32_t phase, uint32_t seed, uint32_t batch,
                               uint32_t index, uint32_t period,
                               uint32_t repeat) {
  openplc_frame_zero(frame);
  frame->fields.magic = OPENPLC_WIRE_MAGIC;
  frame->fields.version = (uint16_t)OPENPLC_WIRE_VERSION;
  frame->fields.type = (uint8_t)type;
  frame->fields.phase = (uint8_t)phase;
  frame->fields.seed = seed;
  frame->fields.batch = (uint16_t)batch;
  frame->fields.index = (uint16_t)index;
  frame->fields.period = (uint16_t)period;
  frame->fields.repeat = (uint8_t)repeat;
}

static uint32_t openplc_frame_checksum(const union openplc_frame *frame) {
  const uint8_t *bytes = (const uint8_t *)&frame->fields;
  uint32_t hash = UINT32_C(2166136261);

  for (uint32_t index = 0U; index < OPENPLC_FRAME_BYTES - 4U; index++) {
    hash ^= (uint32_t)bytes[index];
    hash *= UINT32_C(16777619);
  }
  return hash;
}

static void openplc_frame_seal(union openplc_frame *frame) {
  frame->fields.checksum = openplc_frame_checksum(frame);
}

static int openplc_frame_validate(const union openplc_frame *frame) {
  if (frame->fields.magic != OPENPLC_WIRE_MAGIC ||
      frame->fields.version != OPENPLC_WIRE_VERSION) {
    return OPENPLC_ERR_PROTOCOL;
  }
  if (frame->fields.checksum != openplc_frame_checksum(frame)) {
    return OPENPLC_ERR_CHECKSUM;
  }
  return OPENPLC_OK;
}

static void openplc_slot_reset(struct openplc_io *io) {
  io->tx_seq = 0U;
  io->rx_seq = 0U;
  openplc_store_release_u64(&io->tx->publish_seq, 0U);
}

static void openplc_slot_publish(struct openplc_io *io,
                                 const union openplc_frame *frame) {
  for (uint32_t word = 0U; word < 8U; word++) {
    io->tx->frame[word] = frame->words[word];
  }
  openplc_memory_barrier();
  openplc_store_release_u64(&io->tx->publish_seq, io->tx_seq);
}

static int openplc_slot_poll(struct openplc_io *io, union openplc_frame *frame) {
  uint64_t seq = openplc_load_acquire_u64(&io->rx->publish_seq);

  if (seq == 0U || seq == io->rx_seq) {
    return 0;
  }
  if (io->rx_seq == 0U) {
    if (seq != 1U) {
      return 0;
    }
  } else if (seq != io->rx_seq + 1U) {
    return OPENPLC_ERR_PROTOCOL;
  }
  openplc_memory_barrier();
  for (uint32_t word = 0U; word < 8U; word++) {
    frame->words[word] = io->rx->frame[word];
  }
  io->rx_seq = seq;
  return 1;
}

static int openplc_wait_frame(struct openplc_io *io, union openplc_frame *frame,
                              uint64_t deadline) {
  for (;;) {
    int received = openplc_slot_poll(io, frame);

    if (received != 0) {
      return received;
    }
    if (openplc_read_cntvct() >= deadline) {
      return 0;
    }
  }
}

#if !defined(__ZEPHYR__)
static uint64_t openplc_publish_request(struct openplc_io *io,
                                        union openplc_frame *frame) {
  io->tx_seq++;
  frame->fields.seq = io->tx_seq;
  openplc_frame_seal(frame);
  openplc_slot_publish(io, frame);
  return io->tx_seq;
}
#else
static void openplc_publish_response(struct openplc_io *io,
                                     union openplc_frame *frame,
                                     uint64_t request_seq) {
  io->tx_seq++;
  frame->fields.seq = request_seq;
  openplc_frame_seal(frame);
  openplc_slot_publish(io, frame);
}
#endif

static uint32_t openplc_rotl32(uint32_t value, uint32_t shift) {
  return (value << shift) | (value >> (32U - shift));
}

static uint32_t openplc_hash32(uint32_t value) {
  value ^= value >> 16U;
  value *= UINT32_C(0x7feb352d);
  value ^= value >> 15U;
  value *= UINT32_C(0x846ca68b);
  value ^= value >> 16U;
  return value;
}

static uint32_t openplc_probe_seed(uint32_t repeat, uint32_t phase,
                                   uint32_t batch) {
  uint32_t value = UINT32_C(0x3a6f1e27);

  value ^= repeat * UINT32_C(0x9e3779b9);
  value = openplc_rotl32(value, 13U);
  value ^= phase * UINT32_C(0x85ebca6b);
  value = openplc_rotl32(value, 17U);
  value ^= batch * UINT32_C(0xc2b2ae35);
  return openplc_hash32(value);
}

static uint32_t openplc_station_seed(uint32_t seed, uint32_t station) {
  return openplc_hash32(
      seed ^ ((station + 1U) * UINT32_C(0x27d4eb2f)));
}

static uint32_t openplc_transaction_tag(uint32_t seed, uint32_t period,
                                       uint32_t index) {
  uint32_t value = seed;

  value ^= (period + 1U) * UINT32_C(0x9e3779b9);
  value ^= (index + 1U) * UINT32_C(0x85ebca6b);
  return openplc_hash32(value);
}

#if defined(__ZEPHYR__)
static int32_t openplc_setpoint(uint32_t seed, uint32_t period,
                                uint32_t station) {
  uint32_t value = seed;

  value ^= (period + 1U) * UINT32_C(0xc2b2ae35);
  value ^= (station + 1U) * UINT32_C(0x27d4eb2f);
  return (int32_t)(openplc_hash32(value) & UINT32_C(0x0fff)) -
         INT32_C(2048);
}

static int32_t openplc_sensor_offset(uint32_t seed, uint32_t period,
                                     uint32_t station) {
  uint32_t value = seed;

  value ^= (period + 17U) * UINT32_C(0x9e3779b9);
  value ^= (station + 31U) * UINT32_C(0x85ebca6b);
  return (int32_t)(openplc_hash32(value) & UINT32_C(0x7f)) -
         INT32_C(64);
}
#endif

#if !defined(__ZEPHYR__)
static void openplc_result_init(struct openplc_result *result, uint32_t expected,
                                uint32_t seed) {
  result->expected = expected;
  result->completed = 0U;
  result->effective = 0U;
  result->overruns = 0U;
  result->incorrect = 0U;
  result->dropped = 0U;
  result->protocol = 0U;
  result->late_ns = 0U;
  result->duration_ns = 0U;
  result->checksum = UINT32_C(0x13579bdf) ^ seed;
  result->rt_completed = 0U;
  result->rt_missed = 0U;
  result->rt_state = 0U;
  result->bg_completed = 0U;
  result->bg_checksum = 0U;
  result->consistent = 0U;
  result->stable = 0U;
}

static void openplc_result_finish(struct openplc_result *result) {
  uint8_t consistent =
      (result->completed <= result->expected &&
       result->effective <= result->completed && result->incorrect == 0U &&
       result->dropped == 0U && result->protocol == 0U)
          ? 1U
          : 0U;

  result->consistent = consistent;
  result->stable =
      (consistent != 0U && result->completed == result->expected &&
       result->effective == result->expected && result->overruns == 0U &&
       result->rt_completed == OPENPLC_RT_REQUIRED &&
       result->rt_missed == 0U &&
       result->bg_completed == OPENPLC_BG_REQUIRED &&
       result->bg_checksum != 0U)
          ? 1U
          : 0U;
}

static void openplc_result_mix_response(struct openplc_result *result,
                                        const union openplc_frame *response) {
  result->checksum ^= response->fields.aux;
  result->checksum = openplc_rotl32(result->checksum, 5U);
  for (uint32_t word = 0U; word < 7U; word++) {
    uint32_t value = response->fields.value[word];

    result->checksum ^= value;
    result->checksum = openplc_rotl32(result->checksum, 7U);
    result->checksum += value;
  }
}
#endif

#if !defined(__ZEPHYR__)

struct openplc_linux_pid_state {
  int32_t integral;
  int32_t prev_error;
};

struct openplc_linux_pending {
  uint8_t active;
  uint8_t kind;
  union openplc_frame request;
  int32_t output;
  int32_t next_integral;
  int32_t next_error;
  uint64_t period_deadline;
};

enum openplc_linux_phase {
  OPENPLC_LINUX_UNINIT = 0,
  OPENPLC_LINUX_WAIT_READY,
  OPENPLC_LINUX_SETTLE,
  OPENPLC_LINUX_PERIOD,
  OPENPLC_LINUX_AWAIT_SUMMARY,
  OPENPLC_LINUX_CLEANUP,
};

enum openplc_search_result {
  OPENPLC_SEARCH_ERROR = -1,
  OPENPLC_SEARCH_CONTINUE = 0,
  OPENPLC_SEARCH_DONE = 1,
};

struct openplc_linux_context {
  uint8_t initialized;
  enum openplc_linux_phase phase;
  struct openplc_io io;
  const char *backend;
  uint64_t hello_nonce;
  uint64_t handshake_deadline;
  uint64_t settle_deadline;
  uint64_t cleanup_deadline;
  uint64_t trial_start;
  uint64_t period_cycles;
  const volatile uint32_t *rt_evidence;
  uint32_t evidence_polls;
  uint8_t trial_open;
  uint32_t repeat;
  uint32_t batch;
  uint32_t stage;
  uint32_t step;
  uint32_t seed;
  uint32_t expected;
  uint32_t period;
  struct openplc_result result;
  struct openplc_linux_pending pending;
  uint32_t search_repeat;
  uint32_t search_low;
  uint32_t search_high;
  uint32_t search_batch;
  uint32_t search_stage;
  uint32_t search_step;
  uint32_t repeat_rates[OPENPLC_REPEATS];
};

static struct openplc_linux_pid_state
    openplc_linux_pid_states[OPENPLC_MAX_BATCH];
static struct openplc_linux_context openplc_linux;

static int openplc_linux_read_rt_evidence(
    const struct openplc_linux_context *ctx, uint32_t *completed,
    uint32_t *missed, uint32_t *state) {
  const volatile uint32_t *evidence = ctx->rt_evidence;

  if (evidence == NULL) {
    return 0;
  }
  openplc_memory_barrier();
  if (evidence[0] != OPENPLC_RT_EVIDENCE_READY) {
    return 0;
  }
  openplc_memory_barrier();
  if (evidence[1] != ctx->seed) {
    return 0;
  }
  *completed = evidence[2];
  *missed = evidence[3];
  *state = evidence[4];
  openplc_memory_barrier();
  return 1;
}

static void openplc_linux_snapshot_evidence(
    struct openplc_linux_context *ctx) {
  uint32_t rt_completed = 0U;
  uint32_t rt_missed = 0U;
  uint32_t rt_state = 0U;
  uint32_t bg_completed = 0U;
  uint32_t bg_checksum = 0U;

  if (openplc_linux_read_rt_evidence(ctx, &rt_completed, &rt_missed,
                                     &rt_state) != 0) {
    ctx->result.rt_completed = rt_completed;
    ctx->result.rt_missed = rt_missed;
    ctx->result.rt_state = rt_state;
  }
  tier_bg_read(&bg_completed, &bg_checksum);
  ctx->result.bg_completed = bg_completed;
  ctx->result.bg_checksum = bg_checksum;
}

_Noreturn static void openplc_linux_exit_fail(const char *backend,
                                              const char *reason, int error) {
  printf("INDUSTRIAL_TIERED_FAIL backend=%s reason=%s error=%d\n",
         backend != NULL ? backend : "invalid",
         reason != NULL ? reason : "internal", error);
  fflush(stdout);
  _exit(1);
}

static void openplc_linux_print_runtime(const char *backend) {
  printf("INDUSTRIAL_TIERED_RUNTIME backend=%s version=v4.4.1 "
         "commit=fe0ccceb95406c3ad35ad9aa6490966b8cd09be7 engine=plc_main\n",
         backend);
  fflush(stdout);
}

static void openplc_linux_print_plan(const char *backend) {
  printf("INDUSTRIAL_TIERED_PLAN backend=%s protocol=industrial-tiered "
         "period_ms=%u periods=%u repeats=%u max_batch=%u "
         "search=double-then-bisect settle_ms=%u "
         "rt_period_us=%u rt_required=%u bg_required=%u bg_samples=%u\n",
         backend, (unsigned int)OPENPLC_PERIOD_MS,
         (unsigned int)OPENPLC_PERIODS, (unsigned int)OPENPLC_REPEATS,
         (unsigned int)OPENPLC_MAX_BATCH, (unsigned int)OPENPLC_SETTLE_MS,
         (unsigned int)OPENPLC_RT_PERIOD_US,
         (unsigned int)OPENPLC_RT_REQUIRED,
         (unsigned int)OPENPLC_BG_REQUIRED,
         (unsigned int)OPENPLC_BG_SAMPLES);
  fflush(stdout);
}

static void openplc_linux_print_trial(const char *backend, uint32_t repeat,
                                      uint32_t batch, uint32_t stage,
                                      uint32_t step,
                                      const struct openplc_result *result) {
  printf("INDUSTRIAL_TIERED_TRIAL backend=%s repeat=%u phase=closed batch=%u "
         "stage=%u step=%u period_ms=%u periods=%u expected=%u completed=%u "
         "effective=%u overruns=%u incorrect=%u dropped=%u protocol=%u "
         "late_ns=%u duration_ns=%u checksum=0x%08x consistent=%u stable=%u "
         "rt_completed=%u rt_missed=%u bg_completed=%u bg_checksum=0x%08x\n",
         backend, (unsigned int)repeat, (unsigned int)batch,
         (unsigned int)stage, (unsigned int)step,
         (unsigned int)OPENPLC_PERIOD_MS, (unsigned int)OPENPLC_PERIODS,
         (unsigned int)result->expected, (unsigned int)result->completed,
         (unsigned int)result->effective, (unsigned int)result->overruns,
         (unsigned int)result->incorrect, (unsigned int)result->dropped,
         (unsigned int)result->protocol, (unsigned int)result->late_ns,
         (unsigned int)result->duration_ns,
         (unsigned int)result->checksum, (unsigned int)result->consistent,
         (unsigned int)result->stable, (unsigned int)result->rt_completed,
         (unsigned int)result->rt_missed,
         (unsigned int)result->bg_completed,
         (unsigned int)result->bg_checksum);
  fflush(stdout);
}

static void openplc_linux_print_repeat(const char *backend, uint32_t repeat,
                                       uint32_t valid, uint32_t closed_rate) {
  printf("INDUSTRIAL_TIERED_REPEAT backend=%s repeat=%u valid=%u "
         "closed_transactions_per_s=%u\n",
         backend, (unsigned int)repeat, (unsigned int)valid,
         (unsigned int)closed_rate);
  fflush(stdout);
}

static void openplc_linux_print_summary(const char *backend,
                                        uint32_t closed_rate) {
  printf("INDUSTRIAL_TIERED_SUMMARY backend=%s repeats=%u valid=1 "
         "closed_transactions_per_s=%u\n",
         backend, (unsigned int)OPENPLC_REPEATS, (unsigned int)closed_rate);
  fflush(stdout);
}

static void openplc_linux_print_done(const char *backend) {
  printf("INDUSTRIAL_TIERED_DONE backend=%s status=ok\n", backend);
  fflush(stdout);
}

_Noreturn static void openplc_linux_fatal(struct openplc_linux_context *ctx,
                                          const char *reason, int error,
                                          uint32_t protocol_flag,
                                          uint32_t incorrect_flag,
                                          uint32_t dropped_flag) {
  uint64_t now = openplc_read_cntvct();

  if (protocol_flag != 0U) {
    ctx->result.protocol = 1U;
  }
  if (incorrect_flag != 0U) {
    ctx->result.incorrect = 1U;
  }
  if (dropped_flag != 0U) {
    ctx->result.dropped = 1U;
  }
  ctx->result.duration_ns =
      openplc_duration_ns(ctx->trial_start, now, ctx->io.frequency);
  if (ctx->trial_open != 0U) {
    openplc_linux_snapshot_evidence(ctx);
  }
  openplc_result_finish(&ctx->result);
  if (ctx->trial_open != 0U) {
    openplc_linux_print_trial(ctx->backend, ctx->repeat, ctx->batch,
                              ctx->stage, ctx->step, &ctx->result);
  }
  openplc_linux_exit_fail(ctx->backend, reason, error);
}

_Noreturn static void openplc_linux_send_done_and_exit(
    struct openplc_linux_context *ctx) {
  union openplc_frame request;
  union openplc_frame response;
  uint64_t deadline;
  uint64_t seq;
  int got;
  int err;

  openplc_frame_init(&request, OPENPLC_TYPE_DONE, OPENPLC_PHASE_CLOSED, 0U,
                     0U, 0U, 0U, 0U);
  seq = openplc_publish_request(&ctx->io, &request);
  deadline = openplc_add_cycles(
      openplc_read_cntvct(),
      openplc_cycles_for_ns(ctx->io.frequency, OPENPLC_DONE_TIMEOUT_NS));
  got = openplc_wait_frame(&ctx->io, &response, deadline);
  if (got == 0) {
    openplc_linux_exit_fail(ctx->backend, "timeout", OPENPLC_ERR_TIMEOUT);
  }
  if (got < 0) {
    openplc_linux_exit_fail(ctx->backend, openplc_error_reason(got), got);
  }
  err = openplc_frame_validate(&response);
  if (err != OPENPLC_OK) {
    openplc_linux_exit_fail(ctx->backend, openplc_error_reason(err), err);
  }
  if (response.fields.type != OPENPLC_TYPE_DONE_ACK ||
      response.fields.phase != OPENPLC_PHASE_CLOSED ||
      response.fields.seq != seq) {
    openplc_linux_exit_fail(ctx->backend, "protocol", OPENPLC_ERR_PROTOCOL);
  }
  openplc_linux_print_done(ctx->backend);
  _exit(0);
}

static void openplc_linux_search_reset(struct openplc_linux_context *ctx) {
  ctx->search_repeat = 0U;
  ctx->search_low = 0U;
  ctx->search_high = 0U;
  ctx->search_batch = OPENPLC_BASE_BATCH;
  ctx->search_stage = 0U;
  ctx->search_step = 0U;
  for (uint32_t repeat = 0U; repeat < OPENPLC_REPEATS; repeat++) {
    ctx->repeat_rates[repeat] = 0U;
  }
}

static int openplc_linux_finish_repeat(struct openplc_linux_context *ctx) {
  uint32_t rate = ctx->search_low * 100U;
  uint32_t minimum;

  openplc_linux_print_repeat(ctx->backend, ctx->search_repeat, 1U, rate);
  ctx->repeat_rates[ctx->search_repeat] = rate;
  ctx->search_repeat++;
  if (ctx->search_repeat == OPENPLC_REPEATS) {
    minimum = ctx->repeat_rates[0];
    for (uint32_t repeat = 1U; repeat < OPENPLC_REPEATS; repeat++) {
      if (ctx->repeat_rates[repeat] < minimum) {
        minimum = ctx->repeat_rates[repeat];
      }
    }
    openplc_linux_print_summary(ctx->backend, minimum);
    return OPENPLC_SEARCH_DONE;
  }
  ctx->search_low = 0U;
  ctx->search_high = 0U;
  ctx->search_batch = OPENPLC_BASE_BATCH;
  ctx->search_stage = 0U;
  ctx->search_step = 0U;
  return OPENPLC_SEARCH_CONTINUE;
}

static int openplc_linux_search_advance(struct openplc_linux_context *ctx) {
  if (ctx->search_stage == 0U) {
    if (ctx->result.stable != 0U) {
      ctx->search_low = ctx->search_batch;
      if (ctx->search_batch >= OPENPLC_MAX_BATCH) {
        return OPENPLC_SEARCH_ERROR;
      }
      if (ctx->search_batch > OPENPLC_MAX_BATCH / 2U) {
        ctx->search_batch = OPENPLC_MAX_BATCH;
      } else {
        ctx->search_batch *= 2U;
      }
      ctx->search_step++;
      return OPENPLC_SEARCH_CONTINUE;
    }
    ctx->search_high = ctx->search_batch;
    if (ctx->search_low == 0U || ctx->search_high <= ctx->search_low) {
      return OPENPLC_SEARCH_ERROR;
    }
    if (ctx->search_high == ctx->search_low + 1U) {
      return openplc_linux_finish_repeat(ctx);
    }
    ctx->search_stage = 1U;
    ctx->search_batch =
        ctx->search_low + (ctx->search_high - ctx->search_low) / 2U;
    ctx->search_step++;
    return OPENPLC_SEARCH_CONTINUE;
  }

  if (ctx->result.stable != 0U) {
    ctx->search_low = ctx->search_batch;
  } else {
    ctx->search_high = ctx->search_batch;
  }
  if (ctx->search_high == ctx->search_low + 1U) {
    return openplc_linux_finish_repeat(ctx);
  }
  ctx->search_batch =
      ctx->search_low + (ctx->search_high - ctx->search_low) / 2U;
  ctx->search_step++;
  return OPENPLC_SEARCH_CONTINUE;
}

static void openplc_linux_finish_trial(struct openplc_linux_context *ctx,
                                       uint64_t end) {
  int advance;

  ctx->result.duration_ns =
      openplc_duration_ns(ctx->trial_start, end, ctx->io.frequency);
  openplc_linux_snapshot_evidence(ctx);
  openplc_result_finish(&ctx->result);
  if (ctx->trial_open != 0U) {
    openplc_linux_print_trial(ctx->backend, ctx->repeat, ctx->batch,
                              ctx->stage, ctx->step, &ctx->result);
  }
  ctx->trial_open = 0U;
  ctx->pending.active = 0U;
  advance = openplc_linux_search_advance(ctx);
  if (advance == OPENPLC_SEARCH_ERROR) {
    openplc_linux_exit_fail(ctx->backend, "unconverged", OPENPLC_ERR_SEARCH);
  }
  if (advance == OPENPLC_SEARCH_DONE) {
    openplc_linux_send_done_and_exit(ctx);
    return;
  }
  ctx->phase = OPENPLC_LINUX_SETTLE;
  ctx->settle_deadline = openplc_add_cycles(
      end, openplc_cycles_for_ms(ctx->io.frequency, OPENPLC_SETTLE_MS));
}

static int openplc_linux_response_matches(
    const union openplc_frame *request, const union openplc_frame *response,
    uint8_t expected_type) {
  return response->fields.type == expected_type &&
         response->fields.phase == OPENPLC_PHASE_CLOSED &&
         response->fields.seq == request->fields.seq &&
         response->fields.seed == request->fields.seed &&
         response->fields.batch == request->fields.batch &&
         response->fields.index == request->fields.index &&
         response->fields.period == request->fields.period &&
         response->fields.repeat == request->fields.repeat &&
         response->fields.aux == request->fields.aux;
}

static int openplc_linux_validate_sample(
    const union openplc_frame *request, const union openplc_frame *ack,
    int32_t *target, int32_t *feedback, int32_t *enable, int32_t *fault,
    int *control_failure) {
  int err = openplc_frame_validate(ack);

  *control_failure = 0;
  if (err != OPENPLC_OK) {
    return err;
  }
  if (!openplc_linux_response_matches(request, ack,
                                      OPENPLC_TYPE_SAMPLE_ACK)) {
    return OPENPLC_ERR_PROTOCOL;
  }
  if ((int32_t)ack->fields.value[6] != OPENPLC_STATUS_OK) {
    *control_failure = 1;
    return OPENPLC_ERR_CONTROL;
  }
  *target = (int32_t)ack->fields.value[0];
  *feedback = (int32_t)ack->fields.value[1];
  *enable = (int32_t)ack->fields.value[2];
  *fault = (int32_t)ack->fields.value[3];

  if (!openplc_i32_in_range(*target, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range(*feedback, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range(*enable, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range(*fault, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range((int32_t)ack->fields.value[4],
                            -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range((int32_t)ack->fields.value[5],
                            -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT)) {
    *control_failure = 1;
    return OPENPLC_ERR_CONTROL;
  }
  return OPENPLC_OK;
}

static int openplc_linux_validate_update(
    const union openplc_frame *request, const union openplc_frame *ack,
    int32_t output, int32_t next_integral, int32_t next_error,
    int *control_failure) {
  int err = openplc_frame_validate(ack);

  *control_failure = 0;
  if (err != OPENPLC_OK) {
    return err;
  }
  if (!openplc_linux_response_matches(request, ack,
                                      OPENPLC_TYPE_UPDATE_ACK)) {
    return OPENPLC_ERR_PROTOCOL;
  }
  if ((int32_t)ack->fields.value[6] != OPENPLC_STATUS_OK) {
    *control_failure = 1;
    return OPENPLC_ERR_CONTROL;
  }
  if (ack->fields.value[0] != (uint32_t)output ||
      ack->fields.value[3] != (uint32_t)next_integral ||
      ack->fields.value[4] != (uint32_t)next_error ||
      !openplc_i32_in_range((int32_t)ack->fields.value[1],
                            -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range((int32_t)ack->fields.value[2],
                            -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT)) {
    *control_failure = 1;
    return OPENPLC_ERR_CONTROL;
  }
  return OPENPLC_OK;
}

static void openplc_linux_mark_overrun(struct openplc_linux_context *ctx,
                                       uint64_t now, uint64_t deadline) {
  ctx->result.overruns = 1U;
  ctx->result.late_ns =
      openplc_late_ns(now, deadline, ctx->io.frequency);
  openplc_linux_finish_trial(ctx, now);
}

static void openplc_linux_poll_cleanup(struct openplc_linux_context *ctx);

static void openplc_linux_enter_cleanup(
    struct openplc_linux_context *ctx, uint32_t kind,
    const union openplc_frame *request, int32_t output,
    int32_t next_integral, int32_t next_error, uint64_t period_deadline) {
  uint64_t now = openplc_read_cntvct();

  ctx->pending.active = 1U;
  ctx->pending.kind = (uint8_t)kind;
  ctx->pending.request = *request;
  ctx->pending.output = output;
  ctx->pending.next_integral = next_integral;
  ctx->pending.next_error = next_error;
  ctx->pending.period_deadline = period_deadline;
  ctx->result.overruns = 1U;
  ctx->result.late_ns =
      openplc_late_ns(now, period_deadline, ctx->io.frequency);
  ctx->cleanup_deadline = openplc_add_cycles(
      now, openplc_cycles_for_ns(ctx->io.frequency,
                                 OPENPLC_CLEANUP_TIMEOUT_NS));
  ctx->phase = OPENPLC_LINUX_CLEANUP;
  openplc_linux_poll_cleanup(ctx);
}

static void openplc_linux_poll_cleanup(struct openplc_linux_context *ctx) {
  union openplc_frame response;
  uint64_t now = openplc_read_cntvct();
  uint64_t wait_deadline;
  uint64_t late;
  int32_t target = 0;
  int32_t feedback = 0;
  int32_t enable = 0;
  int32_t fault = 0;
  int control_failure = 0;
  int got;
  int err;

  if (ctx->pending.active == 0U) {
    openplc_linux_finish_trial(ctx, now);
    return;
  }
  if (now >= ctx->cleanup_deadline) {
    ctx->result.late_ns = openplc_late_ns(
        now, ctx->pending.period_deadline, ctx->io.frequency);
    openplc_linux_fatal(ctx, "timeout", OPENPLC_ERR_TIMEOUT, 0U, 0U, 1U);
  }

  wait_deadline = openplc_add_cycles(
      now, openplc_cycles_for_ns(ctx->io.frequency,
                                 OPENPLC_CLEANUP_SYNC_NS));
  if (wait_deadline > ctx->cleanup_deadline) {
    wait_deadline = ctx->cleanup_deadline;
  }
  got = openplc_wait_frame(&ctx->io, &response, wait_deadline);
  if (got < 0) {
    openplc_linux_fatal(ctx, openplc_error_reason(got), got, 1U, 0U, 0U);
  }
  if (got == 0) {
    now = openplc_read_cntvct();
    if (now >= ctx->cleanup_deadline) {
      ctx->result.late_ns = openplc_late_ns(
          now, ctx->pending.period_deadline, ctx->io.frequency);
      openplc_linux_fatal(ctx, "timeout", OPENPLC_ERR_TIMEOUT, 0U, 0U, 1U);
    }
    return;
  }

  now = openplc_read_cntvct();
  late = openplc_late_ns(now, ctx->pending.period_deadline,
                         ctx->io.frequency);
  if (late > ctx->result.late_ns) {
    ctx->result.late_ns = late;
  }

  if (ctx->pending.kind == OPENPLC_TYPE_SAMPLE) {
    err = openplc_linux_validate_sample(&ctx->pending.request, &response,
                                        &target, &feedback, &enable, &fault,
                                        &control_failure);
    if (err != OPENPLC_OK) {
      openplc_linux_fatal(
          ctx, openplc_error_reason(err), err,
          1U,
          (uint32_t)control_failure, 0U);
    }
  } else {
    err = openplc_linux_validate_update(
        &ctx->pending.request, &response, ctx->pending.output,
        ctx->pending.next_integral, ctx->pending.next_error,
        &control_failure);
    if (err != OPENPLC_OK) {
      openplc_linux_fatal(
          ctx, openplc_error_reason(err), err,
          1U,
          (uint32_t)control_failure, 0U);
    }
    ctx->result.completed++;
    openplc_result_mix_response(&ctx->result, &response);
  }

  ctx->pending.active = 0U;
  openplc_linux_finish_trial(ctx, now);
}

static void openplc_linux_run_period(struct openplc_linux_context *ctx) {
  uint64_t now = openplc_read_cntvct();
  uint64_t deadline = openplc_add_cycles(
      ctx->trial_start,
      (uint64_t)(ctx->period + 1U) * ctx->period_cycles);

  if (now > deadline) {
    openplc_linux_mark_overrun(ctx, now, deadline);
    return;
  }

  for (uint32_t index = 0U; index < ctx->batch; index++) {
    union openplc_frame sample;
    union openplc_frame sample_ack;
    union openplc_frame update;
    union openplc_frame update_ack;
    struct openplc_linux_pid_state *pid =
        &openplc_linux_pid_states[index];
    uint32_t tag =
        openplc_transaction_tag(ctx->seed, ctx->period, index);
    uint32_t station_auth = openplc_station_seed(ctx->seed, index);
    int32_t target = 0;
    int32_t feedback = 0;
    int32_t enable = 0;
    int32_t fault = 0;
    int32_t next_integral = 0;
    int32_t next_error = 0;
    int32_t output;
    int control_failure = 0;
    int got;
    int err;

    now = openplc_read_cntvct();
    if (now > deadline) {
      openplc_linux_mark_overrun(ctx, now, deadline);
      return;
    }
    if (!openplc_i32_in_range(pid->integral, -OPENPLC_PID_INPUT_LIMIT,
                              OPENPLC_PID_INPUT_LIMIT) ||
        !openplc_i32_in_range(pid->prev_error, -OPENPLC_PID_INPUT_LIMIT,
                              OPENPLC_PID_INPUT_LIMIT)) {
      openplc_linux_fatal(ctx, "control", OPENPLC_ERR_CONTROL, 1U, 1U, 0U);
    }

    openplc_frame_init(&sample, OPENPLC_TYPE_SAMPLE, OPENPLC_PHASE_CLOSED,
                       ctx->seed, ctx->batch, index, ctx->period,
                       ctx->repeat);
    sample.fields.aux = tag;
    sample.fields.value[0] = (uint32_t)pid->integral;
    sample.fields.value[1] = (uint32_t)pid->prev_error;
    sample.fields.value[2] = station_auth;
    (void)openplc_publish_request(&ctx->io, &sample);

    got = openplc_wait_frame(&ctx->io, &sample_ack, deadline);
    if (got < 0) {
      openplc_linux_fatal(ctx, openplc_error_reason(got), got, 1U, 0U, 0U);
    }
    if (got == 0) {
      openplc_linux_enter_cleanup(ctx, OPENPLC_TYPE_SAMPLE, &sample, 0, 0, 0,
                                  deadline);
      return;
    }

    err = openplc_linux_validate_sample(&sample, &sample_ack, &target,
                                        &feedback, &enable, &fault,
                                        &control_failure);
    if (err != OPENPLC_OK) {
      openplc_linux_fatal(
          ctx, openplc_error_reason(err), err,
          1U,
          (uint32_t)control_failure, 0U);
    }

    now = openplc_read_cntvct();
    if (now > deadline) {
      openplc_linux_mark_overrun(ctx, now, deadline);
      return;
    }

    output = bench_pid(target, feedback, pid->integral, pid->prev_error,
                       enable, fault, &next_integral, &next_error);
    if (!openplc_i32_in_range(output, -OPENPLC_PID_OUTPUT_LIMIT,
                              OPENPLC_PID_OUTPUT_LIMIT) ||
        !openplc_i32_in_range(next_integral,
                              -OPENPLC_PID_INTEGRAL_LIMIT,
                              OPENPLC_PID_INTEGRAL_LIMIT) ||
        !openplc_i32_in_range(next_error, -OPENPLC_PID_INPUT_LIMIT,
                              OPENPLC_PID_INPUT_LIMIT) ||
        ((enable == 0 || fault != 0) &&
         (output != 0 || next_integral != 0 || next_error != 0))) {
      openplc_linux_fatal(ctx, "control", OPENPLC_ERR_CONTROL, 1U, 1U, 0U);
    }
    pid->integral = next_integral;
    pid->prev_error = next_error;

    now = openplc_read_cntvct();
    if (now > deadline) {
      openplc_linux_mark_overrun(ctx, now, deadline);
      return;
    }

    openplc_frame_init(&update, OPENPLC_TYPE_UPDATE, OPENPLC_PHASE_CLOSED,
                       ctx->seed, ctx->batch, index, ctx->period,
                       ctx->repeat);
    update.fields.aux = tag;
    update.fields.value[0] = (uint32_t)output;
    update.fields.value[1] = (uint32_t)next_integral;
    update.fields.value[2] = (uint32_t)next_error;
    update.fields.value[3] = (uint32_t)target;
    update.fields.value[4] = (uint32_t)feedback;
    update.fields.value[5] = (uint32_t)enable;
    update.fields.value[6] = (uint32_t)fault;
    (void)openplc_publish_request(&ctx->io, &update);

    got = openplc_wait_frame(&ctx->io, &update_ack, deadline);
    if (got < 0) {
      openplc_linux_fatal(ctx, openplc_error_reason(got), got, 1U, 0U, 0U);
    }
    if (got == 0) {
      openplc_linux_enter_cleanup(ctx, OPENPLC_TYPE_UPDATE, &update, output,
                                  next_integral, next_error, deadline);
      return;
    }

    control_failure = 0;
    err = openplc_linux_validate_update(
        &update, &update_ack, output, next_integral, next_error,
        &control_failure);
    if (err != OPENPLC_OK) {
      openplc_linux_fatal(
          ctx, openplc_error_reason(err), err,
          1U,
          (uint32_t)control_failure, 0U);
    }

    openplc_result_mix_response(&ctx->result, &sample_ack);
    openplc_result_mix_response(&ctx->result, &update_ack);
    ctx->result.completed++;

    now = openplc_read_cntvct();
    if (now > deadline) {
      openplc_linux_mark_overrun(ctx, now, deadline);
      return;
    }
    ctx->result.effective++;
  }

  now = openplc_read_cntvct();
  if (now > deadline) {
    openplc_linux_mark_overrun(ctx, now, deadline);
    return;
  }
  ctx->period++;
  if (ctx->period >= OPENPLC_PERIODS) {
    ctx->phase = OPENPLC_LINUX_AWAIT_SUMMARY;
  }
}

static void openplc_linux_begin_trial(struct openplc_linux_context *ctx,
                                      uint64_t now) {
  ctx->repeat = ctx->search_repeat;
  ctx->batch = ctx->search_batch;
  ctx->stage = ctx->search_stage;
  ctx->step = ctx->search_step;
  ctx->seed =
      openplc_probe_seed(ctx->repeat, OPENPLC_PHASE_CLOSED, ctx->batch);
  ctx->expected = ctx->batch * OPENPLC_PERIODS;
  openplc_result_init(&ctx->result, ctx->expected, ctx->seed);
  for (uint32_t index = 0U; index < ctx->batch; index++) {
    openplc_linux_pid_states[index].integral = 0;
    openplc_linux_pid_states[index].prev_error = 0;
  }
  ctx->trial_start = now;
  ctx->period = 0U;
  ctx->trial_open = 1U;
  ctx->pending.active = 0U;
  ctx->evidence_polls = 0U;
  ctx->phase = OPENPLC_LINUX_PERIOD;
  tier_bg_begin(ctx->trial_start, ctx->io.frequency, ctx->seed);
  openplc_linux_run_period(ctx);
}

static void openplc_linux_handle_ready(struct openplc_linux_context *ctx) {
  union openplc_frame ready;
  uint64_t now = openplc_read_cntvct();
  uint64_t nonce;
  int got = openplc_slot_poll(&ctx->io, &ready);
  int err;

  if (got < 0) {
    openplc_linux_exit_fail(ctx->backend, openplc_error_reason(got), got);
  }
  if (got == 0) {
    if (now >= ctx->handshake_deadline) {
      openplc_linux_exit_fail(ctx->backend, "timeout",
                              OPENPLC_ERR_TIMEOUT);
    }
    return;
  }

  err = openplc_frame_validate(&ready);
  if (err != OPENPLC_OK) {
    openplc_linux_exit_fail(ctx->backend, openplc_error_reason(err), err);
  }
  nonce = ((uint64_t)ready.fields.value[1] << 32U) |
          (uint64_t)ready.fields.value[0];
  if (ready.fields.type != OPENPLC_TYPE_READY ||
      ready.fields.phase != OPENPLC_PHASE_CLOSED ||
      ready.fields.seq != ctx->io.tx_seq || nonce != ctx->hello_nonce) {
    openplc_linux_exit_fail(ctx->backend, "protocol",
                            OPENPLC_ERR_PROTOCOL);
  }

  openplc_linux_search_reset(ctx);
  ctx->phase = OPENPLC_LINUX_SETTLE;
  ctx->settle_deadline = openplc_add_cycles(
      now, openplc_cycles_for_ms(ctx->io.frequency, OPENPLC_SETTLE_MS));
}

static void openplc_linux_handle_summary(struct openplc_linux_context *ctx) {
  uint64_t now = openplc_read_cntvct();
  uint64_t one_second = openplc_cycles_for_ns(ctx->io.frequency,
                                              OPENPLC_NS_PER_SECOND);
  uint32_t rt_completed = 0U;
  uint32_t rt_missed = 0U;
  uint32_t rt_state = 0U;
  uint32_t duration;

  if (now < openplc_add_cycles(ctx->trial_start, one_second)) {
    return;
  }
  duration = openplc_duration_ns(ctx->trial_start, now, ctx->io.frequency);
  if (duration < OPENPLC_MIN_STABLE_DURATION_NS) {
    return;
  }
  if (openplc_linux_read_rt_evidence(ctx, &rt_completed, &rt_missed,
                                     &rt_state) == 0) {
    ctx->evidence_polls++;
    if (ctx->evidence_polls < OPENPLC_EVIDENCE_POLLS) {
      return;
    }
    openplc_linux_fatal(ctx, "rt-evidence-timeout", OPENPLC_ERR_TIMEOUT, 0U,
                        0U, 0U);
    return;
  }
  ctx->result.rt_completed = rt_completed;
  ctx->result.rt_missed = rt_missed;
  ctx->result.rt_state = rt_state;
  openplc_linux_finish_trial(ctx, now);
}

static void openplc_linux_init(void) {
  const char *env_backend = getenv("INDUSTRIAL_TIERED_BACKEND");
  const char *backend;
  const char *map_reason = "internal";
  volatile void *bar2 = NULL;
  union openplc_frame hello;
  uint64_t frequency;
  uint64_t nonce;
  uint64_t now;
  int bg_result;
  int result;

  if (!openplc_backend_valid(env_backend)) {
    openplc_linux_exit_fail("invalid", "arguments",
                            OPENPLC_ERR_ARGUMENT);
  }
  backend = openplc_streq(env_backend, "kvm") ? "kvm" : "axvisor";
  result = industrial_tiered_linux_map(backend, &bar2, &map_reason);
  if (result != 0 || bar2 == NULL) {
    const char *reason =
        result != 0 ? (map_reason != NULL ? map_reason : "map")
                    : "map-null";

    openplc_linux_exit_fail(backend, reason,
                            result != 0 ? result : OPENPLC_ERR_ARGUMENT);
  }
  frequency = openplc_read_cntfrq();
  if (frequency == 0U) {
    openplc_linux_exit_fail(backend, "timer", OPENPLC_ERR_TIMER);
  }

  openplc_linux.backend = backend;
  openplc_linux.io.frequency = frequency;
  openplc_linux.io.tx_seq = 0U;
  openplc_linux.io.rx_seq = 0U;
  openplc_linux.io.tx =
      (volatile struct openplc_slot *)((volatile uint8_t *)bar2 +
                                       OPENPLC_LINUX_REGION_OFFSET);
  openplc_linux.io.rx =
      (const volatile struct openplc_slot *)((volatile uint8_t *)bar2 +
                                             OPENPLC_ZEPHYR_REGION_OFFSET);
  openplc_linux.rt_evidence =
      (const volatile uint32_t *)((const volatile uint8_t *)bar2 +
                                   OPENPLC_RT_EVIDENCE_OFFSET);
  openplc_linux.evidence_polls = 0U;
  openplc_slot_reset(&openplc_linux.io);
  openplc_linux.period_cycles =
      openplc_cycles_for_ms(frequency, OPENPLC_PERIOD_MS);
  bg_result = tier_bg_init();
  if (bg_result != 0) {
    openplc_linux_exit_fail(backend, "background", bg_result);
  }
  openplc_linux.initialized = 1U;

  openplc_linux_print_runtime(backend);
  openplc_linux_print_plan(backend);

  nonce =
      openplc_read_cntvct() ^ UINT64_C(0x4f50454e504c4334);
  openplc_linux.hello_nonce = nonce;
  openplc_frame_init(&hello, OPENPLC_TYPE_HELLO, OPENPLC_PHASE_CLOSED, 0U,
                     0U, 0U, 0U, 0U);
  hello.fields.value[0] = (uint32_t)nonce;
  hello.fields.value[1] = (uint32_t)(nonce >> 32U);
  (void)openplc_publish_request(&openplc_linux.io, &hello);

  now = openplc_read_cntvct();
  openplc_linux.handshake_deadline = openplc_add_cycles(
      now, openplc_cycles_for_ns(frequency, OPENPLC_START_TIMEOUT_NS));
  openplc_linux.phase = OPENPLC_LINUX_WAIT_READY;
}

void bench_scan(void) {
  uint64_t now;

  if (openplc_linux.initialized == 0U) {
    openplc_linux_init();
    return;
  }

  switch (openplc_linux.phase) {
  case OPENPLC_LINUX_WAIT_READY:
    openplc_linux_handle_ready(&openplc_linux);
    return;
  case OPENPLC_LINUX_SETTLE:
    now = openplc_read_cntvct();
    if (now < openplc_linux.settle_deadline) {
      return;
    }
    openplc_linux_begin_trial(&openplc_linux, now);
    return;
  case OPENPLC_LINUX_PERIOD:
    openplc_linux_run_period(&openplc_linux);
    return;
  case OPENPLC_LINUX_AWAIT_SUMMARY:
    openplc_linux_handle_summary(&openplc_linux);
    return;
  case OPENPLC_LINUX_CLEANUP:
    openplc_linux_poll_cleanup(&openplc_linux);
    return;
  default:
    openplc_linux_exit_fail(openplc_linux.backend != NULL
                                ? openplc_linux.backend
                                : "invalid",
                            "internal", OPENPLC_ERR_ARGUMENT);
  }
}

#else

struct openplc_reference_pid {
  int32_t integral;
  int32_t prev_error;
};

struct openplc_device_state {
  int32_t position;
  int32_t velocity;
  uint32_t checksum;
};

struct openplc_zephyr_trial {
  uint8_t active;
  uint8_t awaiting_update;
  uint32_t seed;
  uint32_t batch;
  uint32_t repeat;
  uint32_t period;
  uint32_t index;
  uint32_t tag;
  int32_t target;
  int32_t feedback;
  int32_t enable;
  int32_t fault;
};

static struct openplc_reference_pid
    openplc_reference_states[OPENPLC_MAX_BATCH];
static struct openplc_device_state
    openplc_device_states[OPENPLC_MAX_BATCH];

static int openplc_zephyr_fail(const char *backend, const char *reason,
                               int error) {
  printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr reason=%s error=%d\n",
         backend != NULL ? backend : "invalid",
         reason != NULL ? reason : "internal", error);
  return error != 0 ? error : -1;
}

static int32_t openplc_reference_pid(int32_t target, int32_t feedback,
                                     int32_t integral, int32_t prev_error,
                                     int32_t enable, int32_t fault,
                                     int32_t *next_integral,
                                     int32_t *next_error) {
  int64_t error;
  int64_t integral_value;
  int64_t numerator;

  if (enable == 0 || fault != 0) {
    *next_integral = 0;
    *next_error = 0;
    return 0;
  }

  error = (int64_t)target - (int64_t)feedback;
  integral_value = (int64_t)integral + error;
  if (integral_value > (int64_t)OPENPLC_PID_INTEGRAL_LIMIT) {
    integral_value = OPENPLC_PID_INTEGRAL_LIMIT;
  } else if (integral_value < -(int64_t)OPENPLC_PID_INTEGRAL_LIMIT) {
    integral_value = -OPENPLC_PID_INTEGRAL_LIMIT;
  }
  *next_integral = (int32_t)integral_value;
  *next_error = (int32_t)error;

  numerator = INT64_C(24) * error +
              INT64_C(2) * integral_value +
              INT64_C(8) * (error - (int64_t)prev_error);
  /* C99 integer division truncates toward zero for signed operands. */
  return openplc_clamp_i32(numerator / INT64_C(16),
                           -OPENPLC_PID_OUTPUT_LIMIT,
                           OPENPLC_PID_OUTPUT_LIMIT);
}

static void openplc_zephyr_init_trial(struct openplc_zephyr_trial *trial,
                                      uint32_t seed, uint32_t batch,
                                      uint32_t repeat) {
  trial->active = 1U;
  trial->awaiting_update = 0U;
  trial->seed = seed;
  trial->batch = batch;
  trial->repeat = repeat;
  trial->period = 0U;
  trial->index = 0U;
  trial->tag = 0U;
  trial->target = 0;
  trial->feedback = 0;
  trial->enable = 0;
  trial->fault = 0;
  tier_rt_begin(seed);

  for (uint32_t index = 0U; index < batch; index++) {
    uint32_t station_seed = openplc_station_seed(seed, index);

    openplc_reference_states[index].integral = 0;
    openplc_reference_states[index].prev_error = 0;
    openplc_device_states[index].position =
        (int32_t)(station_seed & UINT32_C(0x7ff)) - INT32_C(1024);
    openplc_device_states[index].velocity = 0;
    openplc_device_states[index].checksum =
        station_seed ^ UINT32_C(0xa5c35a3c);
  }
}

static int openplc_zephyr_check_request(
    const union openplc_frame *request, uint8_t expected_type) {
  if (request->fields.type != expected_type ||
      request->fields.phase != OPENPLC_PHASE_CLOSED ||
      request->fields.batch == 0U ||
      request->fields.batch > OPENPLC_MAX_BATCH ||
      request->fields.repeat >= OPENPLC_REPEATS ||
      request->fields.period >= OPENPLC_PERIODS ||
      request->fields.index >= request->fields.batch ||
      request->fields.seed !=
          openplc_probe_seed(request->fields.repeat, OPENPLC_PHASE_CLOSED,
                             request->fields.batch) ||
      request->fields.aux !=
          openplc_transaction_tag(request->fields.seed,
                                  request->fields.period,
                                  request->fields.index)) {
    return OPENPLC_ERR_PROTOCOL;
  }
  return OPENPLC_OK;
}

static void openplc_zephyr_build_sample_ack(
    const union openplc_frame *request, union openplc_frame *ack,
    int32_t status, int32_t target, int32_t feedback, int32_t enable,
    int32_t fault, int32_t position, int32_t velocity) {
  openplc_frame_init(ack, OPENPLC_TYPE_SAMPLE_ACK, OPENPLC_PHASE_CLOSED,
                     request->fields.seed, request->fields.batch,
                     request->fields.index, request->fields.period,
                     request->fields.repeat);
  ack->fields.aux = request->fields.aux;
  ack->fields.value[0] = (uint32_t)target;
  ack->fields.value[1] = (uint32_t)feedback;
  ack->fields.value[2] = (uint32_t)enable;
  ack->fields.value[3] = (uint32_t)fault;
  ack->fields.value[4] = (uint32_t)position;
  ack->fields.value[5] = (uint32_t)velocity;
  ack->fields.value[6] = (uint32_t)status;
}

static void openplc_zephyr_build_update_ack(
    const union openplc_frame *request, union openplc_frame *ack,
    int32_t status, int32_t output, int32_t position, int32_t velocity,
    int32_t ref_integral, int32_t ref_error, uint32_t checksum) {
  openplc_frame_init(ack, OPENPLC_TYPE_UPDATE_ACK, OPENPLC_PHASE_CLOSED,
                     request->fields.seed, request->fields.batch,
                     request->fields.index, request->fields.period,
                     request->fields.repeat);
  ack->fields.aux = request->fields.aux;
  ack->fields.value[0] = (uint32_t)output;
  ack->fields.value[1] = (uint32_t)position;
  ack->fields.value[2] = (uint32_t)velocity;
  ack->fields.value[3] = (uint32_t)ref_integral;
  ack->fields.value[4] = (uint32_t)ref_error;
  ack->fields.value[5] = checksum;
  ack->fields.value[6] = (uint32_t)status;
}

static int openplc_zephyr_handle_sample(
    struct openplc_zephyr_trial *trial,
    const union openplc_frame *request, union openplc_frame *response) {
  uint32_t seed = request->fields.seed;
  uint32_t batch = request->fields.batch;
  uint32_t repeat = request->fields.repeat;
  uint32_t period = request->fields.period;
  uint32_t index = request->fields.index;
  uint32_t station_seed;
  int32_t linux_integral;
  int32_t linux_prev_error;
  int32_t target;
  int32_t feedback;
  int32_t enable = 1;
  int32_t fault = 0;
  int32_t offset;
  int is_new_trial;
  int err;
  struct openplc_device_state *device;

  err = openplc_zephyr_check_request(request, OPENPLC_TYPE_SAMPLE);
  if (err != OPENPLC_OK) {
    openplc_zephyr_build_sample_ack(request, response,
                                    OPENPLC_STATUS_CONTEXT, 0, 0, 0, 0, 0,
                                    0);
    return err;
  }

  is_new_trial =
      period == 0U && index == 0U &&
      (trial->active == 0U || trial->seed != seed ||
       trial->batch != batch || trial->repeat != repeat);
  if (is_new_trial != 0) {
    openplc_zephyr_init_trial(trial, seed, batch, repeat);
  } else if (trial->active == 0U || trial->awaiting_update != 0U ||
             trial->seed != seed || trial->batch != batch ||
             trial->repeat != repeat || trial->period != period ||
             trial->index != index) {
    openplc_zephyr_build_sample_ack(request, response,
                                    OPENPLC_STATUS_CONTEXT, 0, 0, 0, 0, 0,
                                    0);
    return OPENPLC_ERR_PROTOCOL;
  }

  station_seed = openplc_station_seed(seed, index);
  linux_integral = (int32_t)request->fields.value[0];
  linux_prev_error = (int32_t)request->fields.value[1];
  if (!openplc_i32_in_range(linux_integral, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range(linux_prev_error, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      request->fields.value[2] != station_seed ||
      linux_integral != openplc_reference_states[index].integral ||
      linux_prev_error != openplc_reference_states[index].prev_error) {
    openplc_zephyr_build_sample_ack(request, response, OPENPLC_STATUS_STATE,
                                    0, 0, 0, 0, 0, 0);
    return OPENPLC_ERR_CONTROL;
  }

  device = &openplc_device_states[index];
  target = openplc_setpoint(seed, period, index);
  offset = openplc_sensor_offset(seed, period, index);
  feedback = openplc_clamp_i32(
      (int64_t)device->position + (int64_t)offset,
      -OPENPLC_DEVICE_POSITION_LIMIT,
      OPENPLC_DEVICE_POSITION_LIMIT);
  if (period == 17U && index == 0U) {
    fault = 1;
  }
  if (period == 53U && index + 1U == batch) {
    enable = 0;
  }
  if (device->position >= 3900 || device->position <= -3900) {
    fault = 1;
  }

  openplc_zephyr_build_sample_ack(request, response, OPENPLC_STATUS_OK,
                                  target, feedback, enable, fault,
                                  device->position, device->velocity);
  trial->tag = request->fields.aux;
  trial->target = target;
  trial->feedback = feedback;
  trial->enable = enable;
  trial->fault = fault;
  trial->awaiting_update = 1U;
  return OPENPLC_OK;
}

static int openplc_zephyr_handle_update(
    struct openplc_zephyr_trial *trial,
    const union openplc_frame *request, union openplc_frame *response) {
  uint32_t seed = request->fields.seed;
  uint32_t batch = request->fields.batch;
  uint32_t repeat = request->fields.repeat;
  uint32_t period = request->fields.period;
  uint32_t index = request->fields.index;
  int32_t output = (int32_t)request->fields.value[0];
  int32_t next_integral = (int32_t)request->fields.value[1];
  int32_t next_error = (int32_t)request->fields.value[2];
  int32_t target = (int32_t)request->fields.value[3];
  int32_t feedback = (int32_t)request->fields.value[4];
  int32_t enable = (int32_t)request->fields.value[5];
  int32_t fault = (int32_t)request->fields.value[6];
  int32_t expected_output;
  int32_t expected_integral;
  int32_t expected_error;
  uint32_t checksum;
  int err;
  struct openplc_device_state *device;

  err = openplc_zephyr_check_request(request, OPENPLC_TYPE_UPDATE);
  if (err != OPENPLC_OK) {
    openplc_zephyr_build_update_ack(request, response,
                                    OPENPLC_STATUS_CONTEXT, 0, 0, 0, 0, 0,
                                    0U);
    return err;
  }
  if (trial->active == 0U || trial->awaiting_update == 0U ||
      trial->seed != seed || trial->batch != batch ||
      trial->repeat != repeat || trial->period != period ||
      trial->index != index || trial->tag != request->fields.aux) {
    openplc_zephyr_build_update_ack(request, response,
                                    OPENPLC_STATUS_CONTEXT, 0, 0, 0, 0, 0,
                                    0U);
    return OPENPLC_ERR_PROTOCOL;
  }
  if (target != trial->target || feedback != trial->feedback ||
      enable != trial->enable || fault != trial->fault) {
    openplc_zephyr_build_update_ack(request, response, OPENPLC_STATUS_ECHO,
                                    0, 0, 0, 0, 0, 0U);
    return OPENPLC_ERR_CONTROL;
  }
  if (!openplc_i32_in_range(target, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range(feedback, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range(enable, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range(fault, -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range(openplc_reference_states[index].integral,
                            -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT) ||
      !openplc_i32_in_range(openplc_reference_states[index].prev_error,
                            -OPENPLC_PID_INPUT_LIMIT,
                            OPENPLC_PID_INPUT_LIMIT)) {
    openplc_zephyr_build_update_ack(request, response, OPENPLC_STATUS_STATE,
                                    0, 0, 0, 0, 0, 0U);
    return OPENPLC_ERR_CONTROL;
  }

  device = &openplc_device_states[index];
  expected_output = openplc_reference_pid(
      target, feedback, openplc_reference_states[index].integral,
      openplc_reference_states[index].prev_error, enable, fault,
      &expected_integral, &expected_error);
  if (output != expected_output || next_integral != expected_integral ||
      next_error != expected_error) {
    openplc_zephyr_build_update_ack(
        request, response, OPENPLC_STATUS_PID, expected_output,
        device->position, device->velocity, expected_integral,
        expected_error, device->checksum);
    return OPENPLC_ERR_CONTROL;
  }

  openplc_reference_states[index].integral = expected_integral;
  openplc_reference_states[index].prev_error = expected_error;
  if (enable == 0 || fault != 0) {
    device->velocity = 0;
  } else {
    device->velocity = openplc_clamp_i32(
        (int64_t)device->velocity + (int64_t)output / INT64_C(8),
        -OPENPLC_DEVICE_VELOCITY_LIMIT,
        OPENPLC_DEVICE_VELOCITY_LIMIT);
    device->position = openplc_clamp_i32(
        (int64_t)device->position +
            (int64_t)device->velocity / INT64_C(8),
        -OPENPLC_DEVICE_POSITION_LIMIT,
        OPENPLC_DEVICE_POSITION_LIMIT);
  }

  checksum = device->checksum;
  checksum ^= request->fields.aux;
  checksum = openplc_rotl32(checksum, 5U);
  checksum += (uint32_t)output;
  checksum = openplc_rotl32(checksum, 7U) ^ (uint32_t)device->position;
  checksum = openplc_rotl32(checksum, 11U) + (uint32_t)device->velocity;
  checksum ^= (uint32_t)expected_integral;
  checksum =
      openplc_rotl32(checksum, 3U) + (uint32_t)expected_error;
  device->checksum = checksum;

  openplc_zephyr_build_update_ack(
      request, response, OPENPLC_STATUS_OK, output, device->position,
      device->velocity, expected_integral, expected_error,
      device->checksum);
  trial->awaiting_update = 0U;
  trial->index++;
  if (trial->index == trial->batch) {
    trial->index = 0U;
    trial->period++;
  }
  if (trial->period >= OPENPLC_PERIODS) {
    trial->active = 0U;
  }
  return OPENPLC_OK;
}

static int openplc_zephyr_handshake(struct openplc_io *io,
                                    const char *backend) {
  union openplc_frame hello;
  union openplc_frame ready;
  uint64_t deadline = openplc_add_cycles(
      openplc_read_cntvct(),
      openplc_cycles_for_ns(io->frequency, OPENPLC_START_TIMEOUT_NS));
  int got = openplc_wait_frame(io, &hello, deadline);
  int err;

  if (got == 0) {
    return openplc_zephyr_fail(backend, "timeout", OPENPLC_ERR_TIMEOUT);
  }
  if (got < 0) {
    return openplc_zephyr_fail(backend, openplc_error_reason(got), got);
  }
  err = openplc_frame_validate(&hello);
  if (err != OPENPLC_OK) {
    return openplc_zephyr_fail(backend, openplc_error_reason(err), err);
  }
  if (hello.fields.type != OPENPLC_TYPE_HELLO ||
      hello.fields.phase != OPENPLC_PHASE_CLOSED ||
      hello.fields.seq != io->rx_seq || hello.fields.seed != 0U ||
      hello.fields.batch != 0U || hello.fields.index != 0U ||
      hello.fields.period != 0U || hello.fields.repeat != 0U) {
    return openplc_zephyr_fail(backend, "protocol",
                               OPENPLC_ERR_PROTOCOL);
  }

  openplc_frame_init(&ready, OPENPLC_TYPE_READY, OPENPLC_PHASE_CLOSED, 0U,
                     0U, 0U, 0U, 0U);
  ready.fields.value[0] = hello.fields.value[0];
  ready.fields.value[1] = hello.fields.value[1];
  openplc_publish_response(io, &ready, hello.fields.seq);
  return OPENPLC_OK;
}

static int openplc_zephyr_main(struct openplc_io *io, const char *backend) {
  struct openplc_zephyr_trial trial = {0};
  int err = openplc_zephyr_handshake(io, backend);

  if (err != OPENPLC_OK) {
    return err;
  }

  for (;;) {
    union openplc_frame request;
    union openplc_frame response;
    uint64_t deadline = openplc_add_cycles(
        openplc_read_cntvct(),
        openplc_cycles_for_ns(io->frequency,
                              OPENPLC_COMMAND_TIMEOUT_NS));
    int got = openplc_wait_frame(io, &request, deadline);

    if (got == 0) {
      return openplc_zephyr_fail(backend, "timeout",
                                 OPENPLC_ERR_TIMEOUT);
    }
    if (got < 0) {
      return openplc_zephyr_fail(backend, openplc_error_reason(got), got);
    }
    err = openplc_frame_validate(&request);
    if (err != OPENPLC_OK) {
      return openplc_zephyr_fail(backend, openplc_error_reason(err), err);
    }
    if (request.fields.seq != io->rx_seq) {
      return openplc_zephyr_fail(backend, "protocol",
                                 OPENPLC_ERR_PROTOCOL);
    }

    if (request.fields.type == OPENPLC_TYPE_DONE) {
      if (request.fields.phase != OPENPLC_PHASE_CLOSED) {
        return openplc_zephyr_fail(backend, "protocol",
                                   OPENPLC_ERR_PROTOCOL);
      }
      openplc_frame_init(&response, OPENPLC_TYPE_DONE_ACK,
                         OPENPLC_PHASE_CLOSED, 0U, 0U, 0U, 0U, 0U);
      openplc_publish_response(io, &response, request.fields.seq);
      return OPENPLC_OK;
    }

    if (request.fields.type == OPENPLC_TYPE_SAMPLE) {
      err = openplc_zephyr_handle_sample(&trial, &request, &response);
      openplc_publish_response(io, &response, request.fields.seq);
      if (err != OPENPLC_OK) {
        return openplc_zephyr_fail(backend, openplc_error_reason(err), err);
      }
      continue;
    }

    if (request.fields.type == OPENPLC_TYPE_UPDATE) {
      err = openplc_zephyr_handle_update(&trial, &request, &response);
      openplc_publish_response(io, &response, request.fields.seq);
      if (err != OPENPLC_OK) {
        return openplc_zephyr_fail(backend, openplc_error_reason(err), err);
      }
      continue;
    }

    return openplc_zephyr_fail(backend, "protocol",
                               OPENPLC_ERR_PROTOCOL);
  }
}

int industrial_tiered_run(volatile void *bar2, const char *backend) {
  struct openplc_io io;
  uint64_t frequency;

  if (bar2 == NULL) {
    return openplc_zephyr_fail(backend, "arguments",
                               OPENPLC_ERR_ARGUMENT);
  }
  if (!openplc_backend_valid(backend)) {
    return openplc_zephyr_fail(backend, "arguments",
                               OPENPLC_ERR_ARGUMENT);
  }
  frequency = openplc_read_cntfrq();
  if (frequency == 0U) {
    return openplc_zephyr_fail(backend, "timer", OPENPLC_ERR_TIMER);
  }

  io.frequency = frequency;
  io.tx_seq = 0U;
  io.rx_seq = 0U;
  io.tx =
      (volatile struct openplc_slot *)((volatile uint8_t *)bar2 +
                                       OPENPLC_ZEPHYR_REGION_OFFSET);
  io.rx =
      (const volatile struct openplc_slot *)((volatile uint8_t *)bar2 +
                                             OPENPLC_LINUX_REGION_OFFSET);
  openplc_slot_reset(&io);
  tier_rt_init(bar2);
  return openplc_zephyr_main(&io, backend);
}

#endif
