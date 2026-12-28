/* SPDX-License-Identifier: Apache-2.0 */

#include "tgos_ivshmem_app.h"

#include <errno.h>
#include <stdint.h>
#include <string.h>

#include <ivshmem.h>
#include <zephyr/kernel.h>

/*
 * Polling mode: both ends switch peer notifications off right after open, so
 * the shared rings are the only progress channel and every wait below is a
 * caller-driven spin with timeout_ms = 0. Each bound turns a stalled peer into
 * a FAIL token instead of an endless spin.
 */
#define LATENCY_DEADLINE_MS (300 * 1000)
/*
 * The Linux side is an ordinary program the board harness starts after this
 * guest is up, so the hello may have to wait for it. The bound matches the run
 * deadline and covers a slow console attach on the host: the Linux program
 * itself fails `reason=hello error=-110` after its own 60 second deadline, so a
 * peer that never arrives still produces an early, named failure on that side.
 */
#define LATENCY_HELLO_DEADLINE_MS LATENCY_DEADLINE_MS
/* Retry gap while the peer lane is still offline; see send_hello(). */
#define LATENCY_HELLO_RETRY_MS 1
#define LATENCY_SEND_DEADLINE_MS (5 * 1000)
#define LATENCY_CLOSE_DEADLINE_MS (30 * 1000)

struct latency {
  const char *stage;
  uint32_t iteration;
  uint64_t echoes;
};

static int configure_polling(struct ivshmem *connection, struct latency *bench);
static int publish_hello(struct ivshmem *connection, struct latency *bench);
static int echo_probes(struct ivshmem *connection, struct latency *bench);
static int close_connection(struct ivshmem *connection, struct latency *bench,
                            int result);
static int report_result(const struct latency *bench, int result);

static int send_hello(struct ivshmem *connection, const void *data, size_t len,
                      int64_t deadline);
static int echo_frame(struct ivshmem *connection, struct latency *bench,
                      const struct tgos_ivshmem_frame *frame);
static int finish_exchange(struct ivshmem *connection, struct latency *bench,
                           const struct tgos_ivshmem_frame *done);
static int send_polling(struct ivshmem *connection, const void *data, size_t len,
                        int64_t deadline);

int main(void) {
  struct ivshmem *connection = NULL;
  struct latency bench = {.stage = "open", .iteration = 0U, .echoes = 0U};
  int result = ivshmem_open_peer(1U, &connection);

  if (result == 0) {
    result = configure_polling(connection, &bench);
  }
  if (result == 0) {
    result = publish_hello(connection, &bench);
  }
  if (result == 0) {
    result = echo_probes(connection, &bench);
  }
  if (connection != NULL) {
    result = close_connection(connection, &bench, result);
  }
  return report_result(&bench, result);
}

static int configure_polling(struct ivshmem *connection, struct latency *bench) {
  /*
   * Both ends run silent from here on: Linux switches its connection off
   * right after its own open, so every later wait on either side polls the
   * shared rings and no doorbell is written.
   */
  bench->stage = "notify-mode";
  return ivshmem_set_notify(connection, 0);
}

static int publish_hello(struct ivshmem *connection, struct latency *bench) {
  struct tgos_ivshmem_frame hello;
  int result;

  bench->stage = "send-hello";
  tgos_ivshmem_latency_hello(&hello);
  result = send_hello(connection, &hello, sizeof(hello),
                      k_uptime_get() + LATENCY_HELLO_DEADLINE_MS);
  if (result != 0) {
    return result;
  }
  printk("IVSHMEM Zephyr latency ready\n");
  return 0;
}

static int echo_probes(struct ivshmem *connection, struct latency *bench) {
  struct tgos_ivshmem_frame frame;
  int64_t deadline;

  /*
   * The probe window opens after the hello: waiting for the Linux program to
   * start belongs to the hello bound above and must not eat the run deadline.
   */
  deadline = k_uptime_get() + LATENCY_DEADLINE_MS;
  for (;;) {
    int result;

    if (k_uptime_get() > deadline) {
      return -ETIMEDOUT;
    }
    bench->stage = "recv";
    result = ivshmem_recv(connection, &frame, sizeof(frame), 0);
    if (result == -EAGAIN) {
      continue;
    }
    if (result < 0) {
      return result;
    }
    if (result != (int)sizeof(frame) ||
        !tgos_ivshmem_latency_frame_is_valid(&frame)) {
      return -EPROTO;
    }

    if (frame.type == TGOS_IVSHMEM_FRAME_DATA) {
      result = echo_frame(connection, bench, &frame);
      if (result != 0) {
        return result;
      }
      bench->echoes++;
      continue;
    }
    if (frame.type == TGOS_IVSHMEM_FRAME_DONE) {
      return finish_exchange(connection, bench, &frame);
    }
    return -EPROTO;
  }
}

static int close_connection(struct ivshmem *connection, struct latency *bench,
                            int result) {
  int close_result = ivshmem_close(connection);

  /*
   * Close on every path after a successful open, including a notify-mode
   * failure, so a failed start never leaves the session published. The pass
   * line below is still printed only after a successful close.
   */
  if (result == 0) {
    bench->stage = "close";
    result = close_result;
  }
  return result;
}

static int report_result(const struct latency *bench, int result) {
  if (result != 0) {
    printk("AXVISOR_IVSHMEM_BENCH_RESULT=FAIL mode=latency reason=%s "
           "iteration=%u error=%d\n",
           bench->stage, bench->iteration, result);
    return 1;
  }

  /*
   * Report the pass only after the session closed cleanly, so a failure that
   * happens while closing can never follow an already printed pass line.
   */
  printk("IVSHMEM Zephyr latency echo pass frame_bytes=%u echoes=%llu "
         "mode=latency\n",
         (unsigned int)TGOS_IVSHMEM_FRAME_BYTES,
         (unsigned long long)bench->echoes);
  return 0;
}

/*
 * Publishes the latency hello, waiting for the Linux peer lane to appear.
 *
 * Unlike the roundtrip sample this side opens before the Linux program runs,
 * and notifications are already off, so the wait cannot block on an interrupt:
 * it retries one nonblocking send until the deadline. Every attempt advances
 * the session handshake inside the library, and the short sleep only keeps an
 * idle wait for the host's console attach from spinning a core flat. The
 * delivery itself is unchanged: one hello record, then the ready line.
 */
static int send_hello(struct ivshmem *connection, const void *data, size_t len,
                      int64_t deadline) {
  for (;;) {
    int result = ivshmem_send(connection, data, len, 0);

    if (result == 0) {
      return 0;
    }
    if (result != -EAGAIN) {
      return result;
    }
    if (k_uptime_get() >= deadline) {
      return -ETIMEDOUT;
    }
    k_msleep(LATENCY_HELLO_RETRY_MS);
  }
}

static int echo_frame(struct ivshmem *connection, struct latency *bench,
                      const struct tgos_ivshmem_frame *frame) {
  bench->iteration = frame->iteration;
  /*
   * One 48 byte probe arrives in a record; echoing the same bytes back
   * keeps the peer's view of the link identical to what Linux sent, and
   * Linux validates every field of the echoed frame.
   */
  bench->stage = "send-echo";
  return send_polling(connection, frame, sizeof(*frame),
                      k_uptime_get() + LATENCY_SEND_DEADLINE_MS);
}

static int finish_exchange(struct ivshmem *connection, struct latency *bench,
                           const struct tgos_ivshmem_frame *done) {
  struct tgos_ivshmem_frame frame;
  struct tgos_ivshmem_frame ack;
  int64_t close_deadline;
  int result;

  bench->iteration = done->iteration;
  bench->stage = "send-ack";
  tgos_ivshmem_ack_init(&ack, done);
  result = send_polling(connection, &ack, sizeof(ack),
                        k_uptime_get() + LATENCY_SEND_DEADLINE_MS);
  if (result != 0) {
    return result;
  }

  /*
   * Linux closes after consuming this ACK. Waiting for that close keeps the
   * ACK from racing an early peer shutdown, matching the roundtrip benchmark's
   * completion handshake. The close is published in the shared session state,
   * so this wait polls it without any peer notification.
   */
  bench->stage = "linux-close";
  close_deadline = k_uptime_get() + LATENCY_CLOSE_DEADLINE_MS;
  for (;;) {
    if (k_uptime_get() > close_deadline) {
      return -ETIMEDOUT;
    }
    result = ivshmem_recv(connection, &frame, sizeof(frame), 0);
    if (result == -EAGAIN) {
      continue;
    }
    if (result == -EPIPE) {
      return 0;
    }
    return result < 0 ? result : -EPROTO;
  }
}

/*
 * One nonblocking send attempt plus retry: a silent peer makes progress only
 * through the shared rings, so a full ring or a handshake still in flight is
 * retried here until the round deadline instead of sleeping in the library.
 */
static int send_polling(struct ivshmem *connection, const void *data, size_t len,
                        int64_t deadline) {
  for (;;) {
    int result = ivshmem_send(connection, data, len, 0);

    if (result == 0) {
      return 0;
    }
    if (result != -EAGAIN) {
      return result;
    }
    if (k_uptime_get() >= deadline) {
      return -ETIMEDOUT;
    }
  }
}
