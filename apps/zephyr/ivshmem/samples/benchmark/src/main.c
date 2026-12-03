/* SPDX-License-Identifier: Apache-2.0 */

#include "tgos_ivshmem_app.h"

#include <errno.h>
#include <stdint.h>
#include <string.h>

#include <ivshmem.h>
#include <zephyr/kernel.h>

static uint8_t echo_payload[TGOS_IVSHMEM_PREPARED_MAX_BYTES];

struct benchmark {
  const char *stage;
  uint32_t case_index;
  uint32_t iteration;
  uint64_t echoed_bytes;
  uint64_t echoed_chunks;
};

struct receive_context {
  size_t expected_len;
  int error;
};

static void copy_request(const void *bytes, size_t len, void *context) {
  struct receive_context *receive = context;

  if (len != receive->expected_len || len > sizeof(echo_payload)) {
    receive->error = -EMSGSIZE;
    return;
  }
  memcpy(echo_payload, bytes, len);
}

static void fill_echo(void *bytes, size_t len, void *context) {
  memcpy(bytes, context, len);
}

static int echo_round(struct ivshmem *connection, struct benchmark *bench,
                      uint32_t len) {
  struct receive_context receive = {.expected_len = len};
  uint8_t expected[TGOS_IVSHMEM_PREPARED_MARKER_BYTES];
  int result;

  bench->stage = "read-request";
  result = ivshmem_read_shared(connection, TGOS_IVSHMEM_TIMEOUT_MS, copy_request,
                               &receive);
  if (result != 0) {
    return result;
  }
  if (receive.error != 0) {
    return receive.error;
  }
  bench->stage = "request-sequence";
  tgos_ivshmem_prepared_mark(expected, bench->case_index, bench->iteration, len);
  if (memcmp(echo_payload, expected, sizeof(expected)) != 0) {
    return -EPROTO;
  }

  /* The request reservation has been released. Use the opposite window now. */
  bench->stage = "publish-echo";
  result = ivshmem_write_shared(connection, 0U, len, TGOS_IVSHMEM_TIMEOUT_MS,
                                fill_echo, echo_payload);
  if (result != 0) {
    return result;
  }
  bench->echoed_bytes += len;
  bench->echoed_chunks++;
  return 0;
}

static int run_benchmark(struct ivshmem *connection, struct benchmark *bench) {
  struct tgos_ivshmem_frame expected;
  struct tgos_ivshmem_frame frame;
  struct tgos_ivshmem_frame ack;
  int result;

  bench->stage = "send-ready";
  tgos_ivshmem_roundtrip_ready(&frame);
  result = ivshmem_send(connection, &frame, sizeof(frame), TGOS_IVSHMEM_TIMEOUT_MS);
  if (result != 0) {
    return result;
  }

  for (bench->case_index = 0U; bench->case_index < TGOS_IVSHMEM_BENCH_CASE_COUNT;
       bench->case_index++) {
    uint32_t len = (uint32_t)tgos_ivshmem_bench_size_at(bench->case_index);

    for (bench->iteration = 0U; bench->iteration < IVSHMEM_BENCH_ITERATIONS;
         bench->iteration++) {
      result = echo_round(connection, bench, len);
      if (result != 0) {
        return result;
      }
    }
  }

  bench->stage = "done-counts";
  if (bench->echoed_bytes != tgos_ivshmem_bench_total_bytes() ||
      bench->echoed_chunks != tgos_ivshmem_bench_total_chunks()) {
    return -EPROTO;
  }
  tgos_ivshmem_roundtrip_done(&expected, bench->echoed_bytes, bench->echoed_chunks);
  bench->stage = "read-done";
  result = ivshmem_recv(connection, &frame, sizeof(frame), TGOS_IVSHMEM_TIMEOUT_MS);
  if (result < 0) {
    return result;
  }
  if (result != (int)sizeof(frame) || memcmp(&frame, &expected, sizeof(frame)) != 0) {
    return -EPROTO;
  }

  bench->stage = "send-done-ack";
  tgos_ivshmem_ack_init(&ack, &frame);
  result = ivshmem_send(connection, &ack, sizeof(ack), TGOS_IVSHMEM_TIMEOUT_MS);
  if (result != 0) {
    return result;
  }

  /* Linux closes after consuming the final ACK. */
  bench->stage = "linux-close";
  result = ivshmem_recv(connection, &frame, sizeof(frame), TGOS_IVSHMEM_TIMEOUT_MS);
  if (result == -EPIPE) {
    return 0;
  }
  return result < 0 ? result : -EPROTO;
}

int main(void) {
  struct ivshmem *connection = NULL;
  struct benchmark bench = {.stage = "open"};
  int result = ivshmem_open_peer(1U, &connection);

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
    printk("AXVISOR_IVSHMEM_BENCH_RESULT=FAIL reason=%s case=%u iteration=%u error=%d\n",
           bench.stage, bench.case_index, bench.iteration, result);
    return 1;
  }

  printk("IVSHMEM Zephyr benchmark echo pass bytes=%llu chunks=%llu mode=roundtrip\n",
         (unsigned long long)bench.echoed_bytes,
         (unsigned long long)bench.echoed_chunks);
  return 0;
}
