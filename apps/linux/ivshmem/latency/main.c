/* SPDX-License-Identifier: Apache-2.0 */

/*
 * Linux side of the ivshmem probe/echo latency benchmark.
 *
 * On the board this binary is an ordinary user program started from the guest
 * console, like the roundtrip benchmark program next to it. The Orange Pi root
 * filesystem already provides /dev, /sys and /proc, the loaded ivshmem module
 * and the harness side `sudo` rule, so the program only opens its peer lane,
 * switches the connection to polling, waits for Zephyr's latency hello, keeps
 * one 48 byte probe in flight at a time and exits with the status the console
 * wrapper turns into its own exit marker.
 */

#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif

#include "ivshmem.h"
#include "tgos_ivshmem_app.h"

#include <errno.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define NS_PER_SECOND UINT64_C(1000000000)
#define NS_PER_US UINT64_C(1000)

#define HELLO_TIMEOUT_NS (60ULL * NS_PER_SECOND)
#define EXCHANGE_TIMEOUT_NS (5ULL * NS_PER_SECOND)

/*
 * Both ends switch peer notifications off right after open, so this program
 * drives every wait as a caller polling loop and never writes a doorbell
 * inside the measured window. The token names that mode in the published
 * lines.
 */
#define LATENCY_NOTIFY_TOKEN "poll"

/* A probe phase only selects the failure token reported for that round. */
enum probe_phase { PROBE_WARMUP, PROBE_MEASURE };

struct latency {
  const char *stage;
  uint32_t iteration;
};

struct latency_samples {
  uint64_t values[TGOS_IVSHMEM_LATENCY_ITERATIONS];
  uint64_t total_ns;
};

static int configure_polling(struct ivshmem *connection, struct latency *lat);
static int wait_for_hello(struct ivshmem *connection, struct latency *lat);
static void announce_mode(void);
static int warmup_exchanges(struct ivshmem *connection, struct latency *lat);
static int sample_exchanges(struct ivshmem *connection, struct latency *lat,
                            struct latency_samples *samples);
static void summarize_samples(const struct latency_samples *samples);
static int finish_exchange(struct ivshmem *connection, struct latency *lat);
static int close_connection(struct ivshmem *connection, struct latency *lat,
                            int result);
static int report_result(const struct latency *lat, int result);

static int exchange_probe(struct ivshmem *connection, struct latency *lat,
                          enum probe_phase phase, uint32_t seq,
                          uint64_t *elapsed_ns);
static int send_until(struct ivshmem *connection, const void *data, size_t len,
                      uint64_t deadline);
static int recv_until(struct ivshmem *connection, void *buffer, size_t cap,
                      uint64_t deadline, uint32_t *spins);
static int deadline_from(uint64_t span_ns, uint64_t *deadline);
static uint64_t monotonic_ns(clockid_t clock_id);
static const char *send_stage(enum probe_phase phase);
static const char *recv_stage(enum probe_phase phase);
static const char *verify_stage(enum probe_phase phase);
static int compare_u64(const void *left, const void *right);
static uint64_t percentile(const uint64_t *sorted, size_t count,
                           uint32_t percent);
static void print_us(const char *name, uint64_t nanoseconds);

int main(void) {
  struct ivshmem *connection = NULL;
  struct latency lat = {.stage = "open", .iteration = 0U};
  static struct latency_samples samples;
  int result;

  setvbuf(stdout, NULL, _IONBF, 0);

  /*
   * The board root filesystem already has the ivshmem module loaded and the
   * device node in place; the library finds the endpoint through the PCI sysfs
   * attributes and its own device node, so opening the peer lane is the first
   * step here, exactly as in the roundtrip benchmark program.
   */
  result = ivshmem_open_peer(0U, &connection);
  if (result == 0) {
    result = configure_polling(connection, &lat);
  }
  if (result == 0) {
    result = wait_for_hello(connection, &lat);
  }
  if (result == 0) {
    announce_mode();
  }
  if (result == 0) {
    result = warmup_exchanges(connection, &lat);
  }
  if (result == 0) {
    result = sample_exchanges(connection, &lat, &samples);
  }
  if (result == 0) {
    summarize_samples(&samples);
  }
  if (result == 0) {
    result = finish_exchange(connection, &lat);
  }
  if (connection != NULL) {
    result = close_connection(connection, &lat, result);
  }
  return report_result(&lat, result);
}

static int configure_polling(struct ivshmem *connection, struct latency *lat) {
  /*
   * Switch the connection silent before the first measured exchange. The
   * session open just published is still announced, and from here on the peer
   * sees this end only through the shared rings, which the spin loops below
   * poll. Both ends must run silent: a peer still waiting for a doorbell would
   * only ever time out.
   */
  lat->stage = "notify-mode";
  return ivshmem_set_notify(connection, 0);
}

static int wait_for_hello(struct ivshmem *connection, struct latency *lat) {
  struct tgos_ivshmem_frame hello;
  struct tgos_ivshmem_frame frame;
  uint64_t deadline;
  int result;

  lat->stage = "hello";
  tgos_ivshmem_latency_hello(&hello);
  result = deadline_from(HELLO_TIMEOUT_NS, &deadline);
  if (result != 0) {
    return result;
  }
  /*
   * Zephyr boots before the harness starts this program, so its hello may
   * already be published in the shared rings, and the session handshake itself
   * only advances inside a send or receive call. Every bounded receive below
   * carries both: the handshake and the record. Notifications were switched off
   * right after open, so this wait polls the shared session state instead of
   * sleeping on an interrupt that will never arrive, and it still reports
   * `reason=hello error=-110` when nothing arrives within the deadline.
   */
  for (;;) {
    if (monotonic_ns(CLOCK_MONOTONIC) >= deadline) {
      return -ETIMEDOUT;
    }
    result = ivshmem_recv(connection, &frame, sizeof(frame), 1000);
    if (result == -EAGAIN) {
      continue;
    }
    if (result < 0) {
      return result;
    }
    if (result != (int)sizeof(frame)) {
      return -EPROTO;
    }
    return memcmp(&frame, &hello, sizeof(frame)) == 0 ? 0 : -EPROTO;
  }
}

static void announce_mode(void) {
  printf("AXVISOR_IVSHMEM_LATENCY_MODE=roundtrip frame_bytes=%u warmup=%u "
         "iterations=%u notify=%s\n",
         TGOS_IVSHMEM_FRAME_BYTES, TGOS_IVSHMEM_LATENCY_WARMUP,
         TGOS_IVSHMEM_LATENCY_ITERATIONS, LATENCY_NOTIFY_TOKEN);
  fflush(stdout);
}

static int warmup_exchanges(struct ivshmem *connection, struct latency *lat) {
  uint64_t elapsed = 0U;

  for (uint32_t iteration = 0U; iteration < TGOS_IVSHMEM_LATENCY_WARMUP;
       iteration++) {
    int result;

    lat->iteration = iteration;
    result = exchange_probe(connection, lat, PROBE_WARMUP, iteration, &elapsed);
    if (result != 0) {
      return result;
    }
  }
  return 0;
}

static int sample_exchanges(struct ivshmem *connection, struct latency *lat,
                            struct latency_samples *samples) {
  samples->total_ns = 0U;
  for (uint32_t iteration = 0U; iteration < TGOS_IVSHMEM_LATENCY_ITERATIONS;
       iteration++) {
    int result;

    lat->iteration = iteration;
    result = exchange_probe(connection, lat, PROBE_MEASURE, iteration,
                            &samples->values[iteration]);
    if (result != 0) {
      return result;
    }
    samples->total_ns += samples->values[iteration];
  }
  return 0;
}

/*
 * The measurement stays in nanoseconds; the published line reports
 * microseconds with the nanosecond remainder kept as three decimals, so a
 * value like 3208 ns prints as 3.208 without losing resolution.
 */
static void summarize_samples(const struct latency_samples *samples) {
  static uint64_t sorted[TGOS_IVSHMEM_LATENCY_ITERATIONS];

  memcpy(sorted, samples->values, sizeof(sorted));
  qsort(sorted, TGOS_IVSHMEM_LATENCY_ITERATIONS, sizeof(sorted[0]), compare_u64);
  printf("[test_output] latency roundtrip frame_bytes=%u iterations=%u "
         "warmup=%u",
         TGOS_IVSHMEM_FRAME_BYTES, TGOS_IVSHMEM_LATENCY_ITERATIONS,
         TGOS_IVSHMEM_LATENCY_WARMUP);
  print_us("min", sorted[0]);
  print_us("avg", samples->total_ns / TGOS_IVSHMEM_LATENCY_ITERATIONS);
  print_us("p50", percentile(sorted, TGOS_IVSHMEM_LATENCY_ITERATIONS, 50U));
  print_us("p95", percentile(sorted, TGOS_IVSHMEM_LATENCY_ITERATIONS, 95U));
  print_us("p99", percentile(sorted, TGOS_IVSHMEM_LATENCY_ITERATIONS, 99U));
  print_us("max", sorted[TGOS_IVSHMEM_LATENCY_ITERATIONS - 1U]);
  printf(" notify=%s\n", LATENCY_NOTIFY_TOKEN);
  fflush(stdout);
}

static int finish_exchange(struct ivshmem *connection, struct latency *lat) {
  struct tgos_ivshmem_frame done;
  struct tgos_ivshmem_frame ack;
  uint64_t deadline;
  uint32_t spins = 0U;
  int result;

  tgos_ivshmem_latency_done(&done, TGOS_IVSHMEM_LATENCY_ITERATIONS,
                            (uint64_t)TGOS_IVSHMEM_LATENCY_ITERATIONS);
  lat->iteration = TGOS_IVSHMEM_LATENCY_ITERATIONS - 1U;

  lat->stage = "done-send";
  result = deadline_from(EXCHANGE_TIMEOUT_NS, &deadline);
  if (result != 0) {
    return result;
  }
  result = send_until(connection, &done, sizeof(done), deadline);
  if (result != 0) {
    return result;
  }

  lat->stage = "done-ack";
  result = deadline_from(EXCHANGE_TIMEOUT_NS, &deadline);
  if (result != 0) {
    return result;
  }
  result = recv_until(connection, &ack, sizeof(ack), deadline, &spins);
  if (result < 0) {
    return result;
  }
  if (result != (int)sizeof(ack)) {
    return -EPROTO;
  }
  return tgos_ivshmem_latency_ack_matches(&done, &ack) ? 0 : -EPROTO;
}

static int close_connection(struct ivshmem *connection, struct latency *lat,
                            int result) {
  int close_result = ivshmem_close(connection);

  /*
   * Close on every path after a successful open, including a notify-mode
   * failure, so a failed start never leaves the session published. Preserve an
   * earlier failure as the reported cause, and only surface a close failure
   * when everything before it succeeded.
   */
  if (result == 0) {
    lat->stage = "close";
    result = close_result;
  }
  return result;
}

static int report_result(const struct latency *lat, int result) {
  if (result != 0) {
    printf("AXVISOR_IVSHMEM_BENCH_RESULT=FAIL mode=latency reason=%s "
           "iteration=%" PRIu32 " error=%d\n",
           lat->stage, lat->iteration, result);
    fflush(stdout);
    return 1;
  }

  printf("AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=latency iterations=%u "
         "frame_bytes=%u roundtrips=%u verified=%u\n",
         TGOS_IVSHMEM_LATENCY_ITERATIONS, TGOS_IVSHMEM_FRAME_BYTES,
         TGOS_IVSHMEM_LATENCY_ITERATIONS, TGOS_IVSHMEM_LATENCY_ITERATIONS);
  /*
   * Sentinel line: it names the end of the measurement inside the guest log,
   * so the board steps can tell a program that finished from one that is still
   * running. The console wrapper prints its own exit marker after this line,
   * and that marker is what detaches the console.
   */
  printf("IVSHMEM_LATENCY_DONE\n");
  fflush(stdout);
  return 0;
}

/*
 * One probe carries one record in flight: send it, then busy-poll with
 * timeout_ms = 0 until the peer's echo comes back. A non-zero timeout would
 * sleep inside the library, so every wait here is a caller driven spin.
 */
static int exchange_probe(struct ivshmem *connection, struct latency *lat,
                          enum probe_phase phase, uint32_t seq,
                          uint64_t *elapsed_ns) {
  struct tgos_ivshmem_frame probe;
  struct tgos_ivshmem_frame echo;
  uint64_t deadline;
  uint64_t start;
  uint64_t end;
  uint32_t spins = 0U;
  int result;

  tgos_ivshmem_latency_probe(&probe, seq);
  start = monotonic_ns(CLOCK_MONOTONIC_RAW);
  if (start == 0U) {
    return -EIO;
  }

  lat->stage = send_stage(phase);
  result = deadline_from(EXCHANGE_TIMEOUT_NS, &deadline);
  if (result != 0) {
    return result;
  }
  result = send_until(connection, &probe, sizeof(probe), deadline);
  if (result != 0) {
    return result;
  }

  lat->stage = recv_stage(phase);
  result = deadline_from(EXCHANGE_TIMEOUT_NS, &deadline);
  if (result != 0) {
    return result;
  }
  result = recv_until(connection, &echo, sizeof(echo), deadline, &spins);
  if (result < 0) {
    return result;
  }
  if (result != (int)sizeof(echo)) {
    return -EPROTO;
  }

  lat->stage = verify_stage(phase);
  if (!tgos_ivshmem_latency_echo_matches(&probe, &echo)) {
    return -EPROTO;
  }
  end = monotonic_ns(CLOCK_MONOTONIC_RAW);
  if (end <= start) {
    return -EIO;
  }
  *elapsed_ns = end - start;
  return 0;
}

static const char *send_stage(enum probe_phase phase) {
  return phase == PROBE_WARMUP ? "warmup-send" : "measure-send";
}

static const char *recv_stage(enum probe_phase phase) {
  return phase == PROBE_WARMUP ? "warmup-recv" : "measure-recv";
}

static const char *verify_stage(enum probe_phase phase) {
  return phase == PROBE_WARMUP ? "warmup-verify" : "measure-verify";
}

static int send_until(struct ivshmem *connection, const void *data, size_t len,
                      uint64_t deadline) {
  for (;;) {
    int result = ivshmem_send(connection, data, len, 0);

    if (result == 0) {
      return 0;
    }
    if (result != -EAGAIN) {
      return result;
    }
    if (monotonic_ns(CLOCK_MONOTONIC) >= deadline) {
      return -ETIMEDOUT;
    }
  }
}

static int recv_until(struct ivshmem *connection, void *buffer, size_t cap,
                      uint64_t deadline, uint32_t *spins) {
  for (;;) {
    int result = ivshmem_recv(connection, buffer, cap, 0);

    if (result >= 0) {
      return result;
    }
    if (result != -EAGAIN) {
      return result;
    }
    *spins += 1U;
    if ((*spins & 0x3fU) == 0U &&
        monotonic_ns(CLOCK_MONOTONIC) >= deadline) {
      return -ETIMEDOUT;
    }
  }
}

static int deadline_from(uint64_t span_ns, uint64_t *deadline) {
  uint64_t start = monotonic_ns(CLOCK_MONOTONIC);

  if (start == 0U) {
    return -EIO;
  }
  *deadline = start + span_ns;
  return 0;
}

static uint64_t monotonic_ns(clockid_t clock_id) {
  struct timespec now;

  if (clock_gettime(clock_id, &now) != 0) {
    return 0U;
  }
  return (uint64_t)now.tv_sec * NS_PER_SECOND + (uint64_t)now.tv_nsec;
}

static int compare_u64(const void *left, const void *right) {
  uint64_t first = *(const uint64_t *)left;
  uint64_t second = *(const uint64_t *)right;

  return (first > second) - (first < second);
}

/* Nearest-rank percentile: the sample at ceil(percent / 100 * count). */
static uint64_t percentile(const uint64_t *sorted, size_t count,
                           uint32_t percent) {
  size_t rank = ((size_t)percent * count + 99U) / 100U;

  if (rank == 0U) {
    rank = 1U;
  }
  if (rank > count) {
    rank = count;
  }
  return sorted[rank - 1U];
}

static void print_us(const char *name, uint64_t nanoseconds) {
  printf(" %s_us=%" PRIu64 ".%03" PRIu64, name, nanoseconds / NS_PER_US,
         nanoseconds % NS_PER_US);
}
