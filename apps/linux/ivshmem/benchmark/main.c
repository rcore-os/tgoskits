/* SPDX-License-Identifier: Apache-2.0 */

#include "ivshmem.h"
#include "tgos_ivshmem_app.h"

#include <errno.h>
#include <inttypes.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <time.h>

#define NS_PER_SECOND UINT64_C(1000000000)
#define US_PER_SECOND UINT64_C(1000000)
#define PAYLOAD_TIMEOUT_NS (TGOS_IVSHMEM_TIMEOUT_MS * UINT64_C(1000000))

static uint8_t prepared_payload[TGOS_IVSHMEM_PREPARED_MAX_BYTES];

struct benchmark {
  const char *stage;
  uint32_t case_index;
  uint32_t iteration;
  uint64_t sent_bytes;
  uint64_t received_bytes;
  uint64_t verified_chunks;
  uint64_t checksum;
};

struct receive_context {
  size_t expected_len;
  uint32_t checksum;
  uint64_t verification_us;
  int error;
};

static uint64_t monotonic_ns(void) {
  struct timespec now;
  int result;

  /* This clock guards timeout deadlines only; it is not a benchmark timer. */
  atomic_signal_fence(memory_order_seq_cst);
  result = clock_gettime(CLOCK_MONOTONIC, &now);
  atomic_signal_fence(memory_order_seq_cst);
  if (result != 0) {
    return 0U;
  }
  return (uint64_t)now.tv_sec * NS_PER_SECOND + (uint64_t)now.tv_nsec;
}

static int wall_time_us(uint64_t *now_us) {
  struct timeval now;
  uint64_t seconds;
  uint64_t micros;

  if (gettimeofday(&now, NULL) != 0) {
    return errno != 0 ? -errno : -EIO;
  }
  if (now.tv_sec < 0 || now.tv_usec < 0 || now.tv_usec >= 1000000) {
    return -EOVERFLOW;
  }
  seconds = (uint64_t)now.tv_sec;
  micros = (uint64_t)now.tv_usec;
  if (seconds > (UINT64_MAX - micros) / US_PER_SECOND) {
    return -EOVERFLOW;
  }
  *now_us = seconds * US_PER_SECOND + micros;
  return 0;
}

static void initialize_payload(void) {
  srand((unsigned int)time(NULL));
  for (size_t offset = 0U; offset < sizeof(prepared_payload); offset++) {
    prepared_payload[offset] = (uint8_t)(rand() % 256);
  }
}

static void change_payload(void) {
  unsigned int changes = (unsigned int)(rand() % 100);

  for (unsigned int change = 0U; change < changes; change++) {
    size_t offset = (size_t)rand() % sizeof(prepared_payload);

    prepared_payload[offset] = (uint8_t)(rand() % 256);
  }
}

static void fill_payload(void *bytes, size_t len, void *context) {
  register const char *source = context;
  register volatile uint32_t *wr_p = bytes;
  uint32_t total = (uint32_t)(len / sizeof(uint32_t));
  uint32_t cnt = 0U;
  /*
   * The reference send loop consumes len / 4 source bytes and zero-extends
   * each one to a 32-bit word. Keep the 128 explicit stores so the workload
   * shape remains present under -O0.
   */

#define SEND_WORD(index) wr_p[index] = (uint32_t)(unsigned char)source[cnt++]
#define SEND_16(base)                                                          \
  SEND_WORD((base) + 0);                                                       \
  SEND_WORD((base) + 1);                                                       \
  SEND_WORD((base) + 2);                                                       \
  SEND_WORD((base) + 3);                                                       \
  SEND_WORD((base) + 4);                                                       \
  SEND_WORD((base) + 5);                                                       \
  SEND_WORD((base) + 6);                                                       \
  SEND_WORD((base) + 7);                                                       \
  SEND_WORD((base) + 8);                                                       \
  SEND_WORD((base) + 9);                                                       \
  SEND_WORD((base) + 10);                                                      \
  SEND_WORD((base) + 11);                                                      \
  SEND_WORD((base) + 12);                                                      \
  SEND_WORD((base) + 13);                                                      \
  SEND_WORD((base) + 14);                                                      \
  SEND_WORD((base) + 15)
  while (cnt + 128U <= total) {
    SEND_16(0);
    SEND_16(16);
    SEND_16(32);
    SEND_16(48);
    SEND_16(64);
    SEND_16(80);
    SEND_16(96);
    SEND_16(112);
    wr_p += 128;
  }
  while (cnt < total) {
    *wr_p++ = (uint32_t)(unsigned char)source[cnt++];
  }
#undef SEND_WORD
#undef SEND_16
  for (size_t tail = (size_t)total * sizeof(uint32_t); tail < len; tail++) {
    ((volatile uint8_t *)bytes)[tail] = 0U;
  }
}

static uint32_t sum_32bit_words(const void *bytes, uint32_t total) {
  register const volatile uint32_t *rd_p = bytes;
  uint32_t sum = 0U;
  uint32_t cnt = 0U;

  /*
   * Keep the reference's 128-word receive blocks and one 32-bit load per word,
   * with modulo-2^32 addition matching the reference word ADD. The explicit
   * expression remains intact under -O0.
   */
#define ADD_WORD(index) +rd_p[(index)]
#define ADD_15(base)                                                           \
  ADD_WORD((base) + 0)                                                         \
  ADD_WORD((base) + 1) ADD_WORD((base) + 2) ADD_WORD((base) + 3)               \
      ADD_WORD((base) + 4) ADD_WORD((base) + 5) ADD_WORD((base) + 6)           \
          ADD_WORD((base) + 7) ADD_WORD((base) + 8) ADD_WORD((base) + 9)       \
              ADD_WORD((base) + 10) ADD_WORD((base) + 11)                      \
                  ADD_WORD((base) + 12) ADD_WORD((base) + 13)                  \
                      ADD_WORD((base) + 14)
#define ADD_16(base)                                                           \
  ADD_WORD((base) + 0)                                                         \
  ADD_WORD((base) + 1) ADD_WORD((base) + 2) ADD_WORD((base) + 3)               \
      ADD_WORD((base) + 4) ADD_WORD((base) + 5) ADD_WORD((base) + 6)           \
          ADD_WORD((base) + 7) ADD_WORD((base) + 8) ADD_WORD((base) + 9)       \
              ADD_WORD((base) + 10) ADD_WORD((base) + 11)                      \
                  ADD_WORD((base) + 12) ADD_WORD((base) + 13)                  \
                      ADD_WORD((base) + 14) ADD_WORD((base) + 15)
  while (cnt + 128U <= total) {
    sum += (rd_p[0] ADD_15(1) ADD_16(16) ADD_16(32) ADD_16(48)
            ADD_16(64) ADD_16(80) ADD_16(96) ADD_16(112));
    rd_p += 128;
    cnt += 128U;
  }
  while (cnt < total) {
    sum += *rd_p++;
    cnt++;
  }
#undef ADD_WORD
#undef ADD_15
#undef ADD_16
  return sum;
}

static int verify_payload(const void *bytes, size_t len) {
  const volatile uint32_t *received = bytes;
  size_t word_count = len / sizeof(uint32_t);
  int mismatch = 0;

  /*
   * Compare every received 32-bit word after the timed reference workload.
   * This covers every transmitted byte and runs while the reservation is live.
   */
  for (size_t word = 0U; word < word_count; word++) {
    uint32_t expected = (uint32_t)prepared_payload[word];
    uint32_t actual = received[word];

    if (actual != expected) {
      mismatch = 1;
    }
  }
  return mismatch != 0 ? -EBADMSG : 0;
}

static void consume_payload(const void *bytes, size_t len, void *context) {
  struct receive_context *receive = context;
  uint64_t verification_start_us;
  uint64_t verification_end_us;
  int result;

  if (len != receive->expected_len || len % sizeof(uint32_t) != 0U) {
    receive->error = -EMSGSIZE;
    return;
  }

  receive->checksum =
      sum_32bit_words(bytes, (uint32_t)(len / sizeof(uint32_t)));

  /* Keep full-payload verification, but outside the measured receive window. */
  result = wall_time_us(&verification_start_us);
  if (result != 0) {
    receive->error = result;
    return;
  }
  receive->error = verify_payload(bytes, len);
  result = wall_time_us(&verification_end_us);
  if (result != 0) {
    receive->error = result;
    return;
  }
  if (verification_end_us <= verification_start_us) {
    receive->error = -ETIME;
    return;
  }
  receive->verification_us = verification_end_us - verification_start_us;
}

static int publish_payload(struct ivshmem *connection, uint32_t len,
                           uint64_t *elapsed_us) {
  uint64_t deadline = monotonic_ns();

  if (deadline == 0U) {
    return -EIO;
  }
  deadline += PAYLOAD_TIMEOUT_NS;
  for (;;) {
    uint64_t timeout_start = monotonic_ns();
    uint64_t wall_start_us;
    int result;

    if (timeout_start == 0U) {
      return -EIO;
    }
    if (timeout_start >= deadline) {
      return -ETIMEDOUT;
    }
    result = wall_time_us(&wall_start_us);
    if (result != 0) {
      return result;
    }
    result = ivshmem_write_shared(connection, 0U, len, 0, fill_payload,
                                  prepared_payload);
    if (result == 0) {
      uint64_t wall_end_us;

      result = wall_time_us(&wall_end_us);
      if (result != 0) {
        return result;
      }
      if (wall_end_us <= wall_start_us) {
        return -ETIME;
      }
      *elapsed_us = wall_end_us - wall_start_us;
      return 0;
    }
    if (result != -EAGAIN) {
      return result;
    }
  }
}

static int receive_payload(struct ivshmem *connection,
                           struct receive_context *receive,
                           uint64_t *elapsed_us) {
  uint64_t deadline = monotonic_ns();

  if (deadline == 0U) {
    return -EIO;
  }
  deadline += PAYLOAD_TIMEOUT_NS;
  for (;;) {
    uint64_t timeout_start = monotonic_ns();
    uint64_t wall_start_us;
    int result;

    if (timeout_start == 0U) {
      return -EIO;
    }
    if (timeout_start >= deadline) {
      return -ETIMEDOUT;
    }
    result = wall_time_us(&wall_start_us);
    if (result != 0) {
      return result;
    }
    result = ivshmem_read_shared(connection, 0, consume_payload, receive);
    if (result == 0) {
      uint64_t wall_end_us;

      if (receive->error != 0) {
        return receive->error;
      }
      result = wall_time_us(&wall_end_us);
      if (result != 0) {
        return result;
      }
      if (wall_end_us <= wall_start_us ||
          wall_end_us - wall_start_us <= receive->verification_us) {
        return -ETIME;
      }
      *elapsed_us = wall_end_us - wall_start_us - receive->verification_us;
      return 0;
    }
    if (result != -EAGAIN) {
      return result;
    }
  }
}

static double bandwidth_mib(uint32_t bytes, uint64_t elapsed_us) {
  return (double)bytes * (double)US_PER_SECOND / (1024.0 * 1024.0 * elapsed_us);
}

static int receive_control(struct ivshmem *connection,
                           const struct tgos_ivshmem_frame *expected) {
  struct tgos_ivshmem_frame frame;
  int result =
      ivshmem_recv(connection, &frame, sizeof(frame), TGOS_IVSHMEM_TIMEOUT_MS);

  if (result < 0) {
    return result;
  }
  if (result != (int)sizeof(frame) ||
      memcmp(&frame, expected, sizeof(frame)) != 0) {
    return -EPROTO;
  }
  return 0;
}

static int run_benchmark(struct ivshmem *connection, struct benchmark *bench) {
  struct tgos_ivshmem_frame control;
  struct tgos_ivshmem_frame ack;
  int result;

  bench->stage = "zephyr-ready";
  tgos_ivshmem_roundtrip_ready(&control);
  result = receive_control(connection, &control);
  if (result != 0) {
    return result;
  }
  puts("AXVISOR_IVSHMEM_BENCH_MODE=roundtrip");

  for (bench->case_index = 0U;
       bench->case_index < TGOS_IVSHMEM_BENCH_CASE_COUNT; bench->case_index++) {
    uint32_t len = (uint32_t)tgos_ivshmem_bench_size_at(bench->case_index);
    double send_sum = 0.0;
    double receive_sum = 0.0;

    for (bench->iteration = 0U; bench->iteration < IVSHMEM_BENCH_ITERATIONS;
         bench->iteration++) {
      struct receive_context receive = {.expected_len = len};
      uint64_t send_us;
      uint64_t receive_us;

      bench->stage = "publish";
      result = publish_payload(connection, len, &send_us);
      if (result != 0) {
        return result;
      }
      bench->sent_bytes += len;

      bench->stage = "receive-echo";
      result = receive_payload(connection, &receive, &receive_us);
      if (result != 0) {
        return result;
      }
      bench->received_bytes += len;
      bench->verified_chunks++;
      bench->checksum += receive.checksum;
      send_sum += bandwidth_mib(len, send_us);
      receive_sum += bandwidth_mib(len, receive_us);
      change_payload();
    }

    /* Preserve the log format consumed by existing CI tooling. */
    printf("[test_output] average sendBandwidth = %.2f MB/s, "
           "average receiveBandwidth = %.2f MB/s, testTime = %u, datasize = "
           "%" PRIu32 "\n",
           send_sum / IVSHMEM_BENCH_ITERATIONS,
           receive_sum / IVSHMEM_BENCH_ITERATIONS,
           (unsigned int)IVSHMEM_BENCH_ITERATIONS, len);
  }

  bench->stage = "done-counts";
  if (bench->sent_bytes != tgos_ivshmem_bench_total_bytes() ||
      bench->received_bytes != bench->sent_bytes ||
      bench->verified_chunks != tgos_ivshmem_bench_total_chunks()) {
    return -EPROTO;
  }
  tgos_ivshmem_roundtrip_done(&control, bench->received_bytes,
                              bench->verified_chunks);
  bench->stage = "send-done";
  result = ivshmem_send(connection, &control, sizeof(control),
                        TGOS_IVSHMEM_TIMEOUT_MS);
  if (result != 0) {
    return result;
  }
  bench->stage = "done-ack";
  tgos_ivshmem_ack_init(&ack, &control);
  return receive_control(connection, &ack);
}

int main(void) {
  struct ivshmem *connection = NULL;
  struct benchmark bench = {.stage = "open"};
  int result;

  setvbuf(stdout, NULL, _IOLBF, 0);
  initialize_payload();
  result = ivshmem_open_peer(0U, &connection);
  if (result == 0) {
    int close_result;

    result = run_benchmark(connection, &bench);
    close_result = ivshmem_close(connection);
    if (result == 0) {
      bench.stage = "close";
      result = close_result;
    }
  }
  if (result != 0) {
    printf("AXVISOR_IVSHMEM_BENCH_RESULT=FAIL reason=%s case=%" PRIu32
           " iteration=%" PRIu32 " error=%d\n",
           bench.stage, bench.case_index, bench.iteration, result);
    return 1;
  }

  printf("IVSHMEM Linux benchmark checksum=%" PRIu64 "\n", bench.checksum);
  printf(
      "AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=roundtrip cases=%u testTime=%u "
      "sent_bytes=%" PRIu64 " received_bytes=%" PRIu64
      " verified_chunks=%" PRIu64 "\n",
      TGOS_IVSHMEM_BENCH_CASE_COUNT, (unsigned int)IVSHMEM_BENCH_ITERATIONS,
      bench.sent_bytes, bench.received_bytes, bench.verified_chunks);
  return 0;
}
