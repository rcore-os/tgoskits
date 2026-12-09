/* SPDX-License-Identifier: Apache-2.0 */

#ifndef STARRY_IVSHMEM_H
#define STARRY_IVSHMEM_H

#include "ivshmem.h"
#include "starry_ivshmem_uapi.h"
#include "tgos_ivshmem_app.h"

#include <stddef.h>
#include <stdint.h>

_Static_assert(IVSHMEM_MAX_RECORD_BYTES == TGOS_IVSHMEM_FRAME_BYTES,
               "common IVSHMEM and application frame record limits must agree");
_Static_assert(IVSHMEM_MAX_TIMEOUT_MS == TGOS_IVSHMEM_TIMEOUT_MS,
               "common IVSHMEM and application timeout limits must agree");

/*
 * The view borrows the connection-owned mappings. The local window is
 * writable and the peer window is read-only; both become invalid at ivshmem_close.
 * Calls on one IVSHMEM handle must be serialized; duplicated descriptors that
 * resolve to the same session inherit the same serialization requirement.
 */
struct starry_ivshmem_payload_view {
  uint64_t generation;
  uint64_t local_offset;
  uint64_t peer_offset;
  size_t capacity;
  uint8_t *local_payload;
  const uint8_t *peer_payload;
};

int starry_ivshmem_payload_get(struct ivshmem *connection,
                             size_t minimum_capacity,
                             struct starry_ivshmem_payload_view *view);
uint64_t starry_now_us(void);
const char *starry_error_name(int error);

#ifdef IVSHMEM_MIX_STARRY_PERMISSIONS
/*
 * Test-only access to the descriptor owned by connection. The returned
 * descriptor must not be closed and becomes invalid when connection closes.
 */
int starry_ivshmem_test_fd(const struct ivshmem *connection);
#endif

#endif /* STARRY_IVSHMEM_H */
