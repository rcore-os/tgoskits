/* SPDX-License-Identifier: Apache-2.0 */

/*
 * Four-guest ivshmem pairwise workload.
 *
 * Zephyr, StarryOS, and Linux each run this file with their fixed peer ID.
 * ArceOS has a separate implementation of the same wire protocol. The common
 * IVSHMEM API carries the protocol while this file keeps only the clock, sleep, and
 * console differences for the three userspace systems.
 */

#include <errno.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#include <ivshmem.h>

#ifdef __ZEPHYR__
#include <zephyr/kernel.h>
#else
#include <stdio.h>
#include <time.h>
#endif

#define PAIRWISE_PEER_COUNT 4U
#define PAIRWISE_REMOTE_COUNT (PAIRWISE_PEER_COUNT - 1U)
#define PAIRWISE_RECORD_BYTES 16U
#define PAIRWISE_HEADER_BYTES 9U
#define PAIRWISE_CHECK_BYTES 7U
#define PAIRWISE_KIND_DATA 1U
#define PAIRWISE_KIND_ACK 2U

#ifndef IVSHMEM_LOCAL_PEER_ID
#error "IVSHMEM_LOCAL_PEER_ID must identify this guest as 0, 1, 2, or 3"
#endif

#if IVSHMEM_LOCAL_PEER_ID < 0 || IVSHMEM_LOCAL_PEER_ID >= PAIRWISE_PEER_COUNT
#error "IVSHMEM_LOCAL_PEER_ID must be in the range 0..3"
#endif

#ifndef IVSHMEM_PAIRWISE_TIMEOUT_MS
#define IVSHMEM_PAIRWISE_TIMEOUT_MS IVSHMEM_MAX_TIMEOUT_MS
#endif

#if IVSHMEM_PAIRWISE_TIMEOUT_MS <= 0 ||                                        \
    IVSHMEM_PAIRWISE_TIMEOUT_MS > IVSHMEM_MAX_TIMEOUT_MS
#error "IVSHMEM_PAIRWISE_TIMEOUT_MS must be in the common IVSHMEM timeout range"
#endif

_Static_assert(PAIRWISE_RECORD_BYTES == 16U,
               "protocol record must be 16 bytes");
_Static_assert(PAIRWISE_HEADER_BYTES + PAIRWISE_CHECK_BYTES ==
                   PAIRWISE_RECORD_BYTES,
               "protocol fields must cover the complete record");
_Static_assert(PAIRWISE_REMOTE_COUNT == 3U, "four guests imply three peers");

struct pairwise_lane {
  uint16_t peer;
  struct ivshmem *connection;
  bool data_sent;
  bool data_seen;
  bool ack_sent;
  bool ack_seen;
};

static uint64_t pairwise_now_ms(void) {
#ifdef __ZEPHYR__
  return (uint64_t)k_uptime_get();
#else
  struct timespec now = {0};

  (void)clock_gettime(CLOCK_MONOTONIC, &now);
  return (uint64_t)now.tv_sec * 1000U + (uint64_t)now.tv_nsec / 1000000U;
#endif
}

static void pairwise_sleep_ms(uint32_t milliseconds) {
#ifdef __ZEPHYR__
  k_msleep((int32_t)milliseconds);
#else
  struct timespec delay = {
      .tv_sec = (time_t)(milliseconds / 1000U),
      .tv_nsec = (long)(milliseconds % 1000U) * 1000000L,
  };

  while (nanosleep(&delay, &delay) != 0 && errno == EINTR) {
  }
#endif
}

static void pairwise_printf(const char *format, ...) {
#ifdef __ZEPHYR__
  va_list arguments;

  va_start(arguments, format);
  vprintk(format, arguments);
  va_end(arguments);
#else
  va_list arguments;

  va_start(arguments, format);
  vprintf(format, arguments);
  va_end(arguments);
#endif
}

static void pairwise_flush(void) {
#ifndef __ZEPHYR__
  (void)fflush(stdout);
#endif
}

static bool pairwise_retryable(int result) {
  return result == -EAGAIN || result == -EINTR;
}

static void pairwise_record_init(uint8_t record[PAIRWISE_RECORD_BYTES],
                                 uint16_t source, uint16_t destination,
                                 uint8_t kind) {
  uint32_t source32 = source;
  uint32_t destination32 = destination;

  record[0] = (uint8_t)'I';
  record[1] = (uint8_t)'V';
  record[2] = (uint8_t)'C';
  record[3] = (uint8_t)'P';
  record[4] = (uint8_t)(source32 & 0xffU);
  record[5] = (uint8_t)((source32 >> 8U) & 0xffU);
  record[6] = (uint8_t)(destination32 & 0xffU);
  record[7] = (uint8_t)((destination32 >> 8U) & 0xffU);
  record[8] = kind;
  for (uint32_t position = PAIRWISE_HEADER_BYTES;
       position < PAIRWISE_RECORD_BYTES; position++) {
    record[position] = (uint8_t)((source32 * 17U) ^ (destination32 * 31U) ^
                                 ((uint32_t)kind * 13U) ^ position);
  }
}

static bool pairwise_record_matches(const uint8_t record[PAIRWISE_RECORD_BYTES],
                                    uint16_t source, uint16_t destination,
                                    uint8_t kind) {
  uint8_t expected[PAIRWISE_RECORD_BYTES];

  pairwise_record_init(expected, source, destination, kind);
  return memcmp(record, expected, sizeof(expected)) == 0;
}

static void
pairwise_close_lanes(struct pairwise_lane lanes[PAIRWISE_REMOTE_COUNT]) {
  for (size_t index = 0U; index < PAIRWISE_REMOTE_COUNT; index++) {
    if (lanes[index].connection != NULL) {
      (void)ivshmem_close(lanes[index].connection);
      lanes[index].connection = NULL;
    }
  }
}

static int
pairwise_init_peers(struct pairwise_lane lanes[PAIRWISE_REMOTE_COUNT],
                    uint64_t deadline) {
  uint16_t expected[PAIRWISE_REMOTE_COUNT];
  uint16_t listed[PAIRWISE_REMOTE_COUNT] = {0};
  size_t expected_index = 0U;
  int result;

  for (uint16_t peer = 0U; peer < PAIRWISE_PEER_COUNT; peer++) {
    if (peer != (uint16_t)IVSHMEM_LOCAL_PEER_ID) {
      expected[expected_index++] = peer;
    }
  }

  for (;;) {
    result = ivshmem_list_peers(listed, PAIRWISE_REMOTE_COUNT);
    if (result == (int)PAIRWISE_REMOTE_COUNT) {
      break;
    }
    if (!pairwise_retryable(result) || pairwise_now_ms() >= deadline) {
      if (result >= 0) {
        return -EPROTO;
      }
      return result;
    }
    pairwise_sleep_ms(1U);
  }

  for (size_t expected_pos = 0U; expected_pos < PAIRWISE_REMOTE_COUNT;
       expected_pos++) {
    bool found = false;

    for (size_t listed_pos = 0U; listed_pos < PAIRWISE_REMOTE_COUNT;
         listed_pos++) {
      if (listed[listed_pos] == expected[expected_pos]) {
        found = true;
      }
    }
    if (!found) {
      return -EPROTO;
    }
  }

  for (size_t index = 0U; index < PAIRWISE_REMOTE_COUNT; index++) {
    lanes[index].peer = expected[index];
  }
  return 0;
}

static int
pairwise_open_lanes(struct pairwise_lane lanes[PAIRWISE_REMOTE_COUNT],
                    uint64_t deadline) {
  for (;;) {
    bool all_open = true;
    bool progressed = false;

    for (size_t index = 0U; index < PAIRWISE_REMOTE_COUNT; index++) {
      struct ivshmem *connection = NULL;
      int result;

      if (lanes[index].connection != NULL) {
        continue;
      }
      all_open = false;
      result = ivshmem_open_peer(lanes[index].peer, &connection);
      if (result == 0) {
        if (connection == NULL) {
          return -EIO;
        }
        lanes[index].connection = connection;
        progressed = true;
        continue;
      }
      if (!pairwise_retryable(result)) {
        return result;
      }
    }

    if (all_open) {
      return 0;
    }
    if (pairwise_now_ms() >= deadline) {
      return -EAGAIN;
    }
    if (!progressed) {
      pairwise_sleep_ms(1U);
    }
  }
}

static bool
pairwise_complete(const struct pairwise_lane lanes[PAIRWISE_REMOTE_COUNT]) {
  for (size_t index = 0U; index < PAIRWISE_REMOTE_COUNT; index++) {
    if (!lanes[index].data_sent || !lanes[index].data_seen ||
        !lanes[index].ack_sent || !lanes[index].ack_seen) {
      return false;
    }
  }
  return true;
}

static int pairwise_exchange(struct pairwise_lane lanes[PAIRWISE_REMOTE_COUNT],
                             uint64_t deadline) {
  while (pairwise_now_ms() < deadline) {
    bool progressed = false;

    for (size_t index = 0U; index < PAIRWISE_REMOTE_COUNT; index++) {
      struct pairwise_lane *lane = &lanes[index];
      uint8_t incoming[PAIRWISE_RECORD_BYTES];
      int result;

      if (!lane->data_sent) {
        uint8_t data[PAIRWISE_RECORD_BYTES];

        pairwise_record_init(data, (uint16_t)IVSHMEM_LOCAL_PEER_ID, lane->peer,
                             PAIRWISE_KIND_DATA);
        result = ivshmem_send(lane->connection, data, sizeof(data), 0);
        if (result == 0) {
          lane->data_sent = true;
          progressed = true;
        } else if (!pairwise_retryable(result)) {
          return result;
        }
      }

      if (lane->data_seen && !lane->ack_sent) {
        uint8_t ack[PAIRWISE_RECORD_BYTES];

        pairwise_record_init(ack, (uint16_t)IVSHMEM_LOCAL_PEER_ID, lane->peer,
                             PAIRWISE_KIND_ACK);
        result = ivshmem_send(lane->connection, ack, sizeof(ack), 0);
        if (result == 0) {
          lane->ack_sent = true;
          progressed = true;
        } else if (!pairwise_retryable(result)) {
          return result;
        }
      }

      result = ivshmem_recv(lane->connection, incoming, sizeof(incoming), 0);
      if (result > 0) {
        progressed = true;
        if (result != (int)PAIRWISE_RECORD_BYTES) {
          return -EBADMSG;
        }
        if (pairwise_record_matches(incoming, lane->peer,
                                    (uint16_t)IVSHMEM_LOCAL_PEER_ID,
                                    PAIRWISE_KIND_DATA)) {
          if (lane->data_seen) {
            return -EPROTO;
          }
          lane->data_seen = true;
        } else if (pairwise_record_matches(incoming, lane->peer,
                                           (uint16_t)IVSHMEM_LOCAL_PEER_ID,
                                           PAIRWISE_KIND_ACK)) {
          if (lane->ack_seen) {
            return -EPROTO;
          }
          lane->ack_seen = true;
        } else {
          return -EPROTO;
        }
      } else if (result == 0) {
        return -EPROTO;
      } else if (!pairwise_retryable(result)) {
        return result;
      }
    }

    if (pairwise_complete(lanes)) {
      return 0;
    }
    if (!progressed) {
      pairwise_sleep_ms(1U);
    }
  }
  return -EAGAIN;
}

int main(void) {
  struct pairwise_lane lanes[PAIRWISE_REMOTE_COUNT] = {0};
  uint64_t deadline = pairwise_now_ms() + (uint64_t)IVSHMEM_PAIRWISE_TIMEOUT_MS;
  const char *stage = "peer-list";
  int result;

  result = pairwise_init_peers(lanes, deadline);
  if (result == 0) {
    stage = "open-peer";
    result = pairwise_open_lanes(lanes, deadline);
  }
  if (result == 0) {
    stage = "exchange";
    result = pairwise_exchange(lanes, deadline);
  }

  if (result == 0) {
    pairwise_printf("IVSHMEM_PAIRWISE_PASS peer=%u peers=%u rx=%u ack=%u\n",
                    (unsigned int)IVSHMEM_LOCAL_PEER_ID,
                    (unsigned int)PAIRWISE_PEER_COUNT,
                    (unsigned int)PAIRWISE_REMOTE_COUNT,
                    (unsigned int)PAIRWISE_REMOTE_COUNT);
    pairwise_flush();
    pairwise_printf("IVSHMEM_PAIRWISE_READY peer=%u\n",
                    (unsigned int)IVSHMEM_LOCAL_PEER_ID);
    pairwise_flush();
    for (;;) {
      pairwise_sleep_ms(1000U);
    }
  }

  pairwise_close_lanes(lanes);
  pairwise_printf("IVSHMEM_PAIRWISE_FAIL peer=%u error=%d stage=%s\n",
                  (unsigned int)IVSHMEM_LOCAL_PEER_ID, result, stage);
  pairwise_flush();
  return 1;
}
