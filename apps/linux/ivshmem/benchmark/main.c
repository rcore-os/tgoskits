/* SPDX-License-Identifier: Apache-2.0 */

#include "ivshmem.h"
#include "tgos_ivshmem_app.h"

#include <errno.h>
#include <inttypes.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

#define NS_PER_SECOND UINT64_C(1000000000)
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
  uint64_t checksum;
  uint64_t comparison_ns;
  int error;
};

static uint64_t monotonic_ns(void) {
  struct timespec now;
  int result;

  /* Keep payload accesses on their side of a timing boundary. */
  atomic_signal_fence(memory_order_seq_cst);
  result = clock_gettime(CLOCK_MONOTONIC, &now);
  atomic_signal_fence(memory_order_seq_cst);
  if (result != 0) {
    return 0U;
  }
  return (uint64_t)now.tv_sec * NS_PER_SECOND + (uint64_t)now.tv_nsec;
}

static void prepare_payload(uint32_t case_index, uint32_t iteration,
                            uint32_t len) {
  for (uint32_t offset = 0U; offset < len; offset += TGOS_IVSHMEM_CHUNK_SIZE) {
    tgos_ivshmem_fill_chunk(prepared_payload + offset, TGOS_IVSHMEM_CHUNK_SIZE,
                            case_index, iteration, offset);
  }
  tgos_ivshmem_prepared_mark(prepared_payload, case_index, iteration, len);
}

static void fill_payload(void *bytes, size_t len, void *context) {
  memcpy(bytes, context, len);
}

static void consume_payload(const void *bytes, size_t len, void *context) {
  struct receive_context *receive = context;
  uint64_t comparison_start;
  uint64_t comparison_end;
  int mismatch;

  if (len != receive->expected_len) {
    receive->error = -EMSGSIZE;
    return;
  }
  receive->checksum = tgos_ivshmem_prepared_checksum(bytes, len);

  /* The receive reservation keeps these bytes readable until this returns. */
  comparison_start = monotonic_ns();
  mismatch = memcmp(bytes, prepared_payload, len);
  comparison_end = monotonic_ns();
  if (comparison_start == 0U || comparison_end < comparison_start) {
    receive->error = -EIO;
    return;
  }
  receive->comparison_ns = comparison_end - comparison_start;
  if (mismatch != 0) {
    receive->error = -EBADMSG;
  }
}

static int publish_payload(struct ivshmem *connection, uint32_t len,
                           uint64_t *elapsed_ns) {
  uint64_t deadline = monotonic_ns();

  if (deadline == 0U) {
    return -EIO;
  }
  deadline += PAYLOAD_TIMEOUT_NS;
  for (;;) {
    uint64_t start = monotonic_ns();
    int result;

    if (start == 0U) {
      return -EIO;
    }
    if (start >= deadline) {
      return -ETIMEDOUT;
    }
    result = ivshmem_write_shared(connection, 0U, len, 0, fill_payload,
                                  prepared_payload);
    if (result == 0) {
      uint64_t end = monotonic_ns();

      if (end <= start) {
        return -EIO;
      }
      *elapsed_ns = end - start;
      return 0;
    }
    if (result != -EAGAIN) {
      return result;
    }
  }
}

static int receive_payload(struct ivshmem *connection,
                           struct receive_context *receive,
                           uint64_t *elapsed_ns) {
  uint64_t deadline = monotonic_ns();

  if (deadline == 0U) {
    return -EIO;
  }
  deadline += PAYLOAD_TIMEOUT_NS;
  for (;;) {
    uint64_t start = monotonic_ns();
    int result;

    if (start == 0U) {
      return -EIO;
    }
    if (start >= deadline) {
      return -ETIMEDOUT;
    }
    result = ivshmem_read_shared(connection, 0, consume_payload, receive);
    if (result == 0) {
      uint64_t end = monotonic_ns();

      if (receive->error != 0) {
        return receive->error;
      }
      if (end <= start || end - start <= receive->comparison_ns) {
        return -EIO;
      }
      *elapsed_ns = end - start - receive->comparison_ns;
      return 0;
    }
    if (result != -EAGAIN) {
      return result;
    }
  }
}

static double bandwidth_mib(uint32_t bytes, uint64_t elapsed_ns) {
  return (double)bytes * (double)NS_PER_SECOND / (1024.0 * 1024.0 * elapsed_ns);
}

static int receive_control(struct ivshmem *connection,
                           const struct tgos_ivshmem_frame *expected) {
  struct tgos_ivshmem_frame frame;
  int result = ivshmem_recv(connection, &frame, sizeof(frame),
                            TGOS_IVSHMEM_TIMEOUT_MS);

  if (result < 0) {
    return result;
  }
  if (result != (int)sizeof(frame) || memcmp(&frame, expected, sizeof(frame)) != 0) {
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

  for (bench->case_index = 0U; bench->case_index < TGOS_IVSHMEM_BENCH_CASE_COUNT;
       bench->case_index++) {
    uint32_t len = (uint32_t)tgos_ivshmem_bench_size_at(bench->case_index);
    double send_sum = 0.0;
    double receive_sum = 0.0;

    for (bench->iteration = 0U; bench->iteration < IVSHMEM_BENCH_ITERATIONS;
         bench->iteration++) {
      struct receive_context receive = {.expected_len = len};
      uint64_t send_ns;
      uint64_t receive_ns;

      prepare_payload(bench->case_index, bench->iteration, len);
      bench->stage = "publish";
      result = publish_payload(connection, len, &send_ns);
      if (result != 0) {
        return result;
      }
      bench->sent_bytes += len;

      bench->stage = "receive-echo";
      result = receive_payload(connection, &receive, &receive_ns);
      if (result != 0) {
        return result;
      }
      bench->received_bytes += len;
      bench->verified_chunks++;
      bench->checksum += receive.checksum;
      send_sum += bandwidth_mib(len, send_ns);
      receive_sum += bandwidth_mib(len, receive_ns);
    }

    /* Preserve the log format consumed by existing CI tooling. */
    printf("[test_output] average sendBandwidth = %.2f MB/s, "
           "average receiveBandwidth = %.2f MB/s, testTime = %u, datasize = %" PRIu32 "\n",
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
  printf("AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=roundtrip cases=%u testTime=%u "
         "sent_bytes=%" PRIu64 " received_bytes=%" PRIu64 " verified_chunks=%" PRIu64 "\n",
         TGOS_IVSHMEM_BENCH_CASE_COUNT, (unsigned int)IVSHMEM_BENCH_ITERATIONS,
         bench.sent_bytes, bench.received_bytes, bench.verified_chunks);
  return 0;
}
