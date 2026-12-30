/* SPDX-License-Identifier: Apache-2.0 */

#ifndef TGOS_IVSHMEM_ROUNDTRIP_H
#define TGOS_IVSHMEM_ROUNDTRIP_H

#include "tgos_ivshmem_app.h"

#define TGOS_IVSHMEM_BENCH_CASE_COUNT 4U
#define TGOS_IVSHMEM_PREPARED_MARKER_MAGIC 0x4c454731U
#define TGOS_IVSHMEM_PREPARED_MARKER_BYTES 16U
#define TGOS_IVSHMEM_PREPARED_MAX_BYTES (10U * 1024U * 1024U)

#ifndef IVSHMEM_BENCH_ITERATIONS
#define IVSHMEM_BENCH_ITERATIONS 100U
#endif

_Static_assert(IVSHMEM_BENCH_ITERATIONS > 0U,
               "benchmark iteration count must be positive");

static inline size_t tgos_ivshmem_bench_size_at(uint32_t case_index) {
  switch (case_index) {
  case 0U:
    return 256U * 1024U;
  case 1U:
    return 512U * 1024U;
  case 2U:
    return 1024U * 1024U;
  default:
    return 10U * 1024U * 1024U;
  }
}

static inline uint64_t tgos_ivshmem_bench_total_bytes(void) {
  uint64_t total = 0U;

  for (uint32_t index = 0U; index < TGOS_IVSHMEM_BENCH_CASE_COUNT; index++) {
    total += (uint64_t)tgos_ivshmem_bench_size_at(index) *
             (uint64_t)IVSHMEM_BENCH_ITERATIONS;
  }
  return total;
}

static inline uint64_t tgos_ivshmem_bench_total_chunks(void) {
  return (uint64_t)TGOS_IVSHMEM_BENCH_CASE_COUNT * (uint64_t)IVSHMEM_BENCH_ITERATIONS;
}

#if IVSHMEM_BENCH_PREPARED
static inline void tgos_ivshmem_prepared_prepare(uint8_t *buffer) {
  for (uint32_t offset = 0U; offset < TGOS_IVSHMEM_PREPARED_MAX_BYTES;
       offset += TGOS_IVSHMEM_CHUNK_SIZE) {
    size_t chunk_len = TGOS_IVSHMEM_PREPARED_MAX_BYTES - offset;

    if (chunk_len > TGOS_IVSHMEM_CHUNK_SIZE) {
      chunk_len = TGOS_IVSHMEM_CHUNK_SIZE;
    }
    tgos_ivshmem_fill_chunk(buffer + offset, chunk_len, 0U, 0U, offset);
  }
}

static inline void tgos_ivshmem_prepared_mark(uint8_t *buffer, uint32_t case_index,
                                          uint32_t iteration,
                                          size_t payload_len) {
  uint32_t marker[TGOS_IVSHMEM_PREPARED_MARKER_BYTES / sizeof(uint32_t)] = {
      tgos_ivshmem_to_le32(TGOS_IVSHMEM_PREPARED_MARKER_MAGIC),
      tgos_ivshmem_to_le32(case_index),
      tgos_ivshmem_to_le32(iteration),
      tgos_ivshmem_to_le32((uint32_t)payload_len),
  };

  memcpy(buffer, marker, sizeof(marker));
}

static inline void tgos_ivshmem_prepared_add_word64(uint64_t word, uint64_t *sum) {
  word = tgos_ivshmem_to_le64(word);
  *sum += (uint64_t)(uint32_t)word + (uint32_t)(word >> 32U);
}

static inline uint64_t tgos_ivshmem_prepared_checksum(const uint8_t *data,
                                                  size_t len) {
  size_t offset = 0U;
  uint64_t sum0 = 0U;
  uint64_t sum1 = 0U;
  uint64_t sum2 = 0U;
  uint64_t sum3 = 0U;

  for (; offset + 32U <= len; offset += 32U) {
    uint64_t word0;
    uint64_t word1;
    uint64_t word2;
    uint64_t word3;

    memcpy(&word0, data + offset + 0U, sizeof(word0));
    memcpy(&word1, data + offset + 8U, sizeof(word1));
    memcpy(&word2, data + offset + 16U, sizeof(word2));
    memcpy(&word3, data + offset + 24U, sizeof(word3));
    tgos_ivshmem_prepared_add_word64(word0, &sum0);
    tgos_ivshmem_prepared_add_word64(word1, &sum1);
    tgos_ivshmem_prepared_add_word64(word2, &sum2);
    tgos_ivshmem_prepared_add_word64(word3, &sum3);
  }
  for (; offset + sizeof(uint32_t) <= len; offset += sizeof(uint32_t)) {
    uint32_t word;

    memcpy(&word, data + offset, sizeof(word));
    sum0 += tgos_ivshmem_to_le32(word);
  }
  for (; offset < len; offset++) {
    sum0 += data[offset];
  }
  return sum0 + sum1 + sum2 + sum3;
}
#endif

#if IVSHMEM_BENCH_PREPARED
static inline void
tgos_ivshmem_roundtrip_ready(struct tgos_ivshmem_frame *frame) {
  tgos_ivshmem_frame_init(frame, TGOS_IVSHMEM_FRAME_PREPARED_HELLO, 0U, 0U, 0U,
                          0U, 0U, 0U);
  frame->flags = TGOS_IVSHMEM_FRAME_FLAG_ROUNDTRIP;
}

static inline void tgos_ivshmem_roundtrip_done(struct tgos_ivshmem_frame *frame,
                                               uint64_t bytes,
                                               uint64_t chunks) {
  tgos_ivshmem_frame_init(frame, TGOS_IVSHMEM_FRAME_DONE,
                          TGOS_IVSHMEM_BENCH_CASE_COUNT,
                          IVSHMEM_BENCH_ITERATIONS, 0U, 0U, bytes, chunks);
  frame->flags = TGOS_IVSHMEM_FRAME_FLAG_ROUNDTRIP;
}
#endif

static inline uint64_t tgos_ivshmem_bandwidth_centi_mib(uint64_t elapsed_us,
                                                    uint64_t bytes) {
  if (elapsed_us == 0U) {
    return 0U;
  }
  return (bytes * 100000000ULL) / (elapsed_us * 1024ULL * 1024ULL);
}

#endif /* TGOS_IVSHMEM_ROUNDTRIP_H */
