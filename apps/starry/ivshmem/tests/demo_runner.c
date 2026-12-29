/* SPDX-License-Identifier: Apache-2.0 */

#include "starry_ivshmem.h"

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct ivshmem {
  int unused;
};

enum test_scenario {
  TEST_SCENARIO_SUCCESS,
  TEST_SCENARIO_MALFORMED,
  TEST_SCENARIO_SEQUENCE,
};

static enum test_scenario scenario;
static struct ivshmem connection;
static uint8_t peer_payload[TGOS_IVSHMEM_DEMO_CASE_COUNT *
                            TGOS_IVSHMEM_CHUNK_SIZE];
static uint32_t next_case;

int ivshmem_demo_main(void);

static int parse_scenario(void) {
  const char *value = getenv("IVSHMEM_TEST_SCENARIO");

  if (value == NULL || strcmp(value, "success") == 0) {
    scenario = TEST_SCENARIO_SUCCESS;
    return 0;
  }
  if (strcmp(value, "malformed") == 0) {
    scenario = TEST_SCENARIO_MALFORMED;
    return 0;
  }
  if (strcmp(value, "sequence") == 0) {
    scenario = TEST_SCENARIO_SEQUENCE;
    return 0;
  }
  fprintf(stderr, "unknown IVSHMEM_TEST_SCENARIO=%s\n", value);
  return -1;
}

int ivshmem_open(struct ivshmem **out) {
  if (out == NULL) {
    return -EINVAL;
  }
  *out = &connection;
  return 0;
}

int starry_ivshmem_payload_get(struct ivshmem *handle,
                               size_t minimum_capacity,
                               struct starry_ivshmem_payload_view *view) {
  if (handle != &connection || view == NULL ||
      minimum_capacity > sizeof(peer_payload)) {
    return -EINVAL;
  }
  view->generation = 1U;
  view->local_offset = 0U;
  view->peer_offset = sizeof(peer_payload);
  view->capacity = sizeof(peer_payload);
  view->local_payload = peer_payload;
  view->peer_payload = peer_payload;
  return 0;
}

int ivshmem_recv(struct ivshmem *handle, void *buffer, size_t cap,
                 int32_t timeout_ms) {
  struct tgos_ivshmem_frame frame;
  size_t payload_len;
  uint64_t checksum = tgos_ivshmem_checksum_begin();

  (void)timeout_ms;
  if (handle != &connection || buffer == NULL) {
    return -EINVAL;
  }
  if (cap == 0U) {
    return -EINVAL;
  }
  if (cap < sizeof(frame)) {
    return -ENOSPC;
  }
  if (next_case >= TGOS_IVSHMEM_DEMO_CASE_COUNT) {
    return -EAGAIN;
  }

  payload_len = tgos_ivshmem_demo_size_at(next_case);
  for (uint32_t offset = 0U; offset < payload_len;
       offset += TGOS_IVSHMEM_CHUNK_SIZE) {
    size_t chunk_len = payload_len - offset;

    if (chunk_len > TGOS_IVSHMEM_CHUNK_SIZE) {
      chunk_len = TGOS_IVSHMEM_CHUNK_SIZE;
    }
    tgos_ivshmem_fill_chunk(peer_payload + offset, chunk_len, next_case, 0U,
                            offset);
    checksum = tgos_ivshmem_checksum_update(
        checksum, peer_payload + offset, chunk_len);
  }
  tgos_ivshmem_frame_init(&frame, TGOS_IVSHMEM_FRAME_DATA, next_case, 0U,
                          payload_len, checksum, payload_len, 0U);
  if (scenario == TEST_SCENARIO_MALFORMED && next_case == 0U) {
    frame.magic ^= 1U;
  } else if (scenario == TEST_SCENARIO_SEQUENCE && next_case == 0U) {
    frame.case_index = 1U;
  }

  memcpy(buffer, &frame, sizeof(frame));
  next_case++;
  return (int)sizeof(frame);
}

int ivshmem_send(struct ivshmem *handle, const void *data, size_t len,
                 int32_t timeout_ms) {
  struct tgos_ivshmem_frame ack;

  (void)timeout_ms;
  if (handle != &connection || data == NULL ||
      len != sizeof(struct tgos_ivshmem_frame)) {
    return -EINVAL;
  }
  memcpy(&ack, data, sizeof(ack));
  if (!tgos_ivshmem_frame_is_valid(&ack) ||
      ack.type != TGOS_IVSHMEM_FRAME_ACK || ack.case_index != next_case - 1U ||
      ack.iteration != 0U) {
    return -EPROTO;
  }
  return 0;
}

int ivshmem_close(struct ivshmem *handle) {
  return handle == &connection ? 0 : -EINVAL;
}

uint64_t starry_now_us(void) { return 0U; }

const char *starry_error_name(int error) {
  if (error == -EPROTO) {
    return "protocol";
  }
  if (error == -ENOSPC) {
    return "payload-too-small";
  }
  if (error == -EAGAIN) {
    return "would-block";
  }
  return "test-error";
}

int main(void) {
  if (parse_scenario() != 0) {
    return 2;
  }
  return ivshmem_demo_main();
}
