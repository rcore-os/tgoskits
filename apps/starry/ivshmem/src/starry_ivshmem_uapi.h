/* SPDX-License-Identifier: Apache-2.0 */

#ifndef STARRY_IVSHMEM_UAPI_H
#define STARRY_IVSHMEM_UAPI_H

#include <stdint.h>
#include <sys/ioctl.h>

/* Pair endpoints use the automatic node. The manager enumerates remote peers. */
#ifndef TGOS_STARRY_IVSHMEM_DEVICE
#define TGOS_STARRY_IVSHMEM_DEVICE "/dev/ivshmem0"
#endif
#ifndef TGOS_STARRY_IVSHMEM_MANAGER
#define TGOS_STARRY_IVSHMEM_MANAGER "/dev/ivshmem"
#endif
#ifndef TGOS_STARRY_IVSHMEM_PEER_DEVICE_FORMAT
#define TGOS_STARRY_IVSHMEM_PEER_DEVICE_FORMAT "/dev/ivshmem-peer%u"
#endif

#define TGOS_STARRY_IVSHMEM_PAYLOAD_INFO_VERSION 1ULL

struct tgos_starry_ivshmem_payload_info {
  uint64_t version;
  uint64_t generation;
  uint64_t local_offset;
  uint64_t peer_offset;
  uint64_t payload_size;
};

struct tgos_starry_ivshmem_peer_list {
  uint64_t peers;
  uint64_t capacity;
  uint64_t count;
  uint32_t local_peer;
  uint32_t max_peers;
};

struct tgos_starry_ivshmem_shared_arg {
  uint32_t operation;
  uint32_t offset;
  uint32_t len;
  uint32_t sequence;
};

#define TGOS_STARRY_IVSHMEM_PAYLOAD_INFO                                       \
  _IOR(0x49, 0x06, struct tgos_starry_ivshmem_payload_info)
#define TGOS_STARRY_IVSHMEM_LIST_PEERS                                         \
  _IOWR(0x49, 0x07, struct tgos_starry_ivshmem_peer_list)
#define TGOS_STARRY_IVSHMEM_SHARED_ARG                                         \
  _IOWR(0x49, 0x08, struct tgos_starry_ivshmem_shared_arg)

#define TGOS_STARRY_IVSHMEM_SHARED_TX_CHECK 1U
#define TGOS_STARRY_IVSHMEM_SHARED_TX_COMMIT 2U
#define TGOS_STARRY_IVSHMEM_SHARED_RX_POLL 3U
#define TGOS_STARRY_IVSHMEM_SHARED_RX_RELEASE 4U

_Static_assert(sizeof(struct tgos_starry_ivshmem_payload_info) == 0x28,
               "payload info ABI must remain 40 bytes");
_Static_assert((uint32_t)TGOS_STARRY_IVSHMEM_PAYLOAD_INFO == 0x80284906U,
               "payload info ioctl must remain _IOR(0x49, 6, payload_info)");
_Static_assert(sizeof(struct tgos_starry_ivshmem_peer_list) == 0x20,
               "peer list ABI must remain 32 bytes");
_Static_assert((uint32_t)TGOS_STARRY_IVSHMEM_LIST_PEERS == 0xC0204907U,
               "peer list ioctl must remain _IOWR(0x49, 7, peer_list)");
_Static_assert(sizeof(struct tgos_starry_ivshmem_shared_arg) == 0x10,
               "shared payload ABI must remain 16 bytes");
_Static_assert((uint32_t)TGOS_STARRY_IVSHMEM_SHARED_ARG == 0xC0104908U,
               "shared payload ioctl must remain _IOWR(0x49, 8, shared_arg)");

#endif /* STARRY_IVSHMEM_UAPI_H */
