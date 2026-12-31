/* SPDX-License-Identifier: Apache-2.0 */

#ifndef TGOS_IVSHMEM_LATENCY_H
#define TGOS_IVSHMEM_LATENCY_H

#include "tgos_ivshmem_app.h"

#define TGOS_IVSHMEM_FRAME_FLAG_LATENCY 0x04U

/*
 * Latency mode sends one 48 byte probe record and waits for the peer to echo
 * the same record back, so both images must use the same iteration and warmup
 * counts. The defaults are the values the board benchmark publishes.
 */
#ifndef TGOS_IVSHMEM_LATENCY_ITERATIONS
#define TGOS_IVSHMEM_LATENCY_ITERATIONS 1000U
#endif

#ifndef TGOS_IVSHMEM_LATENCY_WARMUP
#define TGOS_IVSHMEM_LATENCY_WARMUP 200U
#endif

_Static_assert(TGOS_IVSHMEM_LATENCY_ITERATIONS > 0U,
               "latency iteration count must be positive");

/*
 * Probes carry the sequence in both iteration and value and derive the checksum
 * from it so a stale echo cannot satisfy a later probe. The latency flag has
 * its own validator, independent of the prepared-payload setting.
 */
static inline int
tgos_ivshmem_latency_frame_is_valid(const struct tgos_ivshmem_frame *frame) {
  return frame->magic == TGOS_IVSHMEM_FRAME_MAGIC &&
         frame->version == TGOS_IVSHMEM_FRAME_VERSION &&
         frame->flags == TGOS_IVSHMEM_FRAME_FLAG_LATENCY &&
         frame->chunk_size == TGOS_IVSHMEM_CHUNK_SIZE;
}

static inline int
tgos_ivshmem_latency_ack_matches(const struct tgos_ivshmem_frame *request,
                                 const struct tgos_ivshmem_frame *ack) {
  return tgos_ivshmem_latency_frame_is_valid(ack) &&
         ack->type == TGOS_IVSHMEM_FRAME_ACK && ack->flags == request->flags &&
         ack->value == request->type && ack->case_index == request->case_index &&
         ack->iteration == request->iteration &&
         ack->payload_len == request->payload_len &&
         ack->checksum == request->checksum &&
         ack->total_bytes == request->total_bytes;
}

static inline uint64_t tgos_ivshmem_latency_checksum(uint32_t seq) {
  uint64_t mixed = (uint64_t)seq * 0xbf58476d1ce4e5b9ULL;

  return (mixed ^ (mixed >> 29U)) ^ 0x94d049bb133111ebULL;
}

static inline void tgos_ivshmem_latency_probe(struct tgos_ivshmem_frame *frame,
                                              uint32_t seq) {
  tgos_ivshmem_frame_init(frame, TGOS_IVSHMEM_FRAME_DATA, 0U, seq, 0U,
                          tgos_ivshmem_latency_checksum(seq), 0U, (uint64_t)seq);
  frame->flags = TGOS_IVSHMEM_FRAME_FLAG_LATENCY;
}

static inline void tgos_ivshmem_latency_hello(struct tgos_ivshmem_frame *frame) {
  tgos_ivshmem_frame_init(frame, TGOS_IVSHMEM_FRAME_PREPARED_HELLO, 0U, 0U, 0U,
                          0U, 0U, 0U);
  frame->flags = TGOS_IVSHMEM_FRAME_FLAG_LATENCY;
}

static inline void tgos_ivshmem_latency_done(struct tgos_ivshmem_frame *frame,
                                             uint32_t iterations,
                                             uint64_t roundtrips) {
  tgos_ivshmem_frame_init(frame, TGOS_IVSHMEM_FRAME_DONE, 0U, iterations, 0U, 0U,
                          roundtrips, (uint64_t)iterations);
  frame->flags = TGOS_IVSHMEM_FRAME_FLAG_LATENCY;
}

/*
 * A verified echo carries every probe field back unchanged. Comparing fields
 * instead of raw bytes keeps the check explicit about what the peer returned.
 */
static inline int
tgos_ivshmem_latency_echo_matches(const struct tgos_ivshmem_frame *probe,
                                  const struct tgos_ivshmem_frame *echo) {
  return tgos_ivshmem_latency_frame_is_valid(echo) &&
         echo->type == TGOS_IVSHMEM_FRAME_DATA && echo->flags == probe->flags &&
         echo->case_index == probe->case_index &&
         echo->iteration == probe->iteration &&
         echo->payload_len == probe->payload_len &&
         echo->checksum == probe->checksum &&
         echo->total_bytes == probe->total_bytes && echo->value == probe->value;
}

#endif /* TGOS_IVSHMEM_LATENCY_H */
