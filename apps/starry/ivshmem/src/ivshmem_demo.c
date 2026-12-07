/* SPDX-License-Identifier: Apache-2.0 */

#include "starry_ivshmem.h"

#include <errno.h>
#include <stdint.h>
#include <stdio.h>

static void demo_fail(const char *reason, const struct tgos_ivshmem_frame *frame,
                      int error) {
  if (frame != NULL) {
    fprintf(stderr,
            "IVSHMEM Starry peer failed reason=%s case=%u iteration=%u "
            "error=%s\n",
            reason, frame->case_index, frame->iteration,
            starry_error_name(error));
  } else {
    fprintf(stderr, "IVSHMEM Starry peer failed reason=%s error=%s\n", reason,
            starry_error_name(error));
  }
  fflush(stderr);
}

static int verify_payload(const struct starry_ivshmem_payload_view *payload,
                          const struct tgos_ivshmem_frame *frame,
                          uint32_t *mismatch_offset) {
  uint8_t expected[TGOS_IVSHMEM_CHUNK_SIZE];
  uint64_t actual_checksum = tgos_ivshmem_checksum_begin();
  uint64_t expected_checksum = tgos_ivshmem_checksum_begin();

  for (uint32_t offset = 0U; offset < frame->payload_len;
       offset += TGOS_IVSHMEM_CHUNK_SIZE) {
    size_t chunk_len = frame->payload_len - offset;

    if (chunk_len > TGOS_IVSHMEM_CHUNK_SIZE) {
      chunk_len = TGOS_IVSHMEM_CHUNK_SIZE;
    }
    if (tgos_ivshmem_verify_chunk(payload->peer_payload + offset, expected,
                              chunk_len, frame->case_index, frame->iteration,
                              offset, &actual_checksum,
                              &expected_checksum) != 0) {
      *mismatch_offset = offset;
      return -EBADMSG;
    }
  }
  if (actual_checksum != expected_checksum ||
      actual_checksum != frame->checksum) {
    *mismatch_offset = UINT32_MAX;
    return -EBADMSG;
  }
  return 0;
}

int main(void) {
  struct starry_ivshmem_payload_view payload;
  struct ivshmem *connection = NULL;
  uint32_t next_case = 0U;
  int result;

  setvbuf(stdout, NULL, _IOLBF, 0);
  result = ivshmem_open(&connection);
  if (result != 0) {
    demo_fail("open", NULL, result);
    return 1;
  }
  result = starry_ivshmem_payload_get(
      connection, tgos_ivshmem_demo_size_at(TGOS_IVSHMEM_DEMO_CASE_COUNT - 1U),
      &payload);
  if (result != 0) {
    demo_fail("payload", NULL, result);
    goto out;
  }

  printf("IVSHMEM Starry peer ready device=%s generation=%llu capacity=%zu "
         "local_offset=%llu peer_offset=%llu\n",
         TGOS_STARRY_IVSHMEM_DEVICE, (unsigned long long)payload.generation,
         payload.capacity, (unsigned long long)payload.local_offset,
         (unsigned long long)payload.peer_offset);

  while (next_case < TGOS_IVSHMEM_DEMO_CASE_COUNT) {
    struct tgos_ivshmem_frame frame;
    struct tgos_ivshmem_frame ack;
    int received;
    uint32_t mismatch_offset = 0U;
    size_t expected_len = tgos_ivshmem_demo_size_at(next_case);

    if (next_case == 0U) {
      uint8_t short_buffer[IVSHMEM_MAX_RECORD_BYTES - 1U];

      received = ivshmem_recv(connection, short_buffer, sizeof(short_buffer),
                          TGOS_IVSHMEM_TIMEOUT_MS);
      if (received != -ENOSPC) {
        result = received > 0 ? -EPROTO : received;
        demo_fail("short-buffer", NULL, result);
        goto out;
      }
    }

    received =
        ivshmem_recv(connection, &frame, sizeof(frame), TGOS_IVSHMEM_TIMEOUT_MS);
    if (received != (int)sizeof(frame)) {
      result = received > 0 ? -EPROTO : received;
      demo_fail(received > 0 ? "frame-length" : "receive", NULL, result);
      goto out;
    }
    if (!tgos_ivshmem_frame_is_valid(&frame) ||
        frame.type != TGOS_IVSHMEM_FRAME_DATA) {
      result = -EPROTO;
      demo_fail("frame", &frame, result);
      goto out;
    }
    if (frame.case_index != next_case || frame.iteration != 0U ||
        frame.payload_len != expected_len) {
      result = -EPROTO;
      demo_fail("sequence", &frame, result);
      goto out;
    }

    result = verify_payload(&payload, &frame, &mismatch_offset);
    if (result != 0) {
      fprintf(stderr,
              "IVSHMEM Starry payload mismatch case=%u iteration=%u "
              "offset=%u\n",
              frame.case_index, frame.iteration, mismatch_offset);
      demo_fail("checksum", &frame, result);
      goto out;
    }

    tgos_ivshmem_ack_init(&ack, &frame);
    result = ivshmem_send(connection, &ack, sizeof(ack), TGOS_IVSHMEM_TIMEOUT_MS);
    if (result != 0) {
      demo_fail("ack", &frame, result);
      goto out;
    }
    printf("IVSHMEM Starry verified case=%u bytes=%u checksum=%016llx\n",
           frame.case_index, frame.payload_len,
           (unsigned long long)frame.checksum);
    next_case++;
  }

  printf("IVSHMEM Starry peer pass\n");
out:
  {
    int close_result = ivshmem_close(connection);

    if (close_result != 0 && result == 0) {
      result = close_result;
      demo_fail("close", NULL, result);
    }
  }
  return result == 0 ? 0 : 1;
}
