/* SPDX-License-Identifier: Apache-2.0 */

#ifndef IVC_LANE_INTERNAL_H_
#define IVC_LANE_INTERNAL_H_

#include <errno.h>
#include <stddef.h>
#include <stdint.h>

/*
 * Shared C geometry for multi-peer owner output regions. This is an internal
 * layout helper, not part of the application-facing IVC ABI.
 */
#define IVSHMEM_PCI_FEATURE_MESSAGE_LANES (1U << 1)
#define IVC_LANE_ALIGNMENT 0x1000U
#define IVC_LANE_MESSAGE_SIZE 8192U
#define IVC_LANE_PAYLOAD_OFFSET 8192U
#define IVC_LANE_MIN_PEERS 3U
#define IVC_LANE_MAX_PEERS 100U

/*
 * Shared hardware contract of the AXIV v3 device and message layout. Every
 * client that admits the device and decodes BAR0 or BAR2 uses these values
 * directly, so they are defined once here instead of per client.
 */
#define IVSHMEM_PCI_CLASS_CODE 0xff0000U
#define IVSHMEM_PCI_REVISION_V3 3U
#define IVSHMEM_PCI_CLASS_REVISION_V3 \
    ((IVSHMEM_PCI_CLASS_CODE << 8U) | IVSHMEM_PCI_REVISION_V3)
#define IVSHMEM_TRANSPORT_CAP_VERSION 2U
#define IVSHMEM_PCI_FEATURE_PEER_EPOCH (1U << 0)
#define IVSHMEM_PCI_FEATURE_DOORBELL_BITMAP (1U << 2)
#define IVSHMEM_EVENT_STATUS_DOORBELL (1U << 0)
#define IVSHMEM_EVENT_STATUS_PEER_EPOCH (1U << 1)
#define IVSHMEM_DOORBELL_BITMAP_OFFSET 0x40U
#define IVSHMEM_DOORBELL_BITMAP_WORDS 4U

/*
 * The epoch table starts at 0x200 for every peer count: the state entries never
 * exceed 100 u32 words, so one fixed base can never overlap them and clients do
 * not need a per-size branch.
 */
#define IVC_LANE_EPOCH_BASE 0x200U
#define IVC_LANE_EPOCH_STRIDE 8U

#if IVC_LANE_PAYLOAD_OFFSET < IVC_LANE_MESSAGE_SIZE
#error "IVC payload window must follow the Message V1 channel"
#endif

#if (IVC_LANE_PAYLOAD_OFFSET % IVC_LANE_ALIGNMENT) != 0U
#error "IVC payload offset must be page aligned"
#endif

#if IVC_LANE_MESSAGE_SIZE != (2U * IVC_LANE_ALIGNMENT)
#error "IVC message channel must fill two pages without an internal hole"
#endif

#if IVSHMEM_PCI_CLASS_REVISION_V3 != 0xff000003U
#error "IVC PCI 32-bit CLASSREV must place class 0xff0000 in bits 31:8 and revision 3 in bits 7:0"
#endif

static inline uint32_t ivc_lane_epoch_base(uint32_t max_peers)
{
    /* The base is peer-count independent; the parameter is kept so existing
     * call sites already reject a device whose advertised base differs. */
    (void)max_peers;
    return IVC_LANE_EPOCH_BASE;
}

struct ivc_lane_range {
    size_t offset;
    size_t length;
};

static inline int ivc_lane_stride(uint32_t max_peers, size_t output_size,
                                  size_t *lane_stride)
{
    size_t remote_peers;
    size_t stride;

    if (lane_stride == NULL)
        return -EINVAL;
    if (max_peers < IVC_LANE_MIN_PEERS ||
        max_peers > IVC_LANE_MAX_PEERS)
        return -EINVAL;
    if (output_size == 0U)
        return -ERANGE;
    if ((output_size % IVC_LANE_ALIGNMENT) != 0U)
        return -EINVAL;

    remote_peers = (size_t)(max_peers - 1U);
    stride = (output_size / remote_peers) / IVC_LANE_ALIGNMENT;
    if (stride > SIZE_MAX / IVC_LANE_ALIGNMENT)
        return -EOVERFLOW;
    stride *= IVC_LANE_ALIGNMENT;
    if (stride < IVC_LANE_PAYLOAD_OFFSET)
        return -ERANGE;

    *lane_stride = stride;
    return 0;
}

static inline int ivc_lane_range(uint32_t owner, uint32_t target,
                                 uint32_t max_peers, size_t output_size,
                                 struct ivc_lane_range *range)
{
    struct ivc_lane_range result;
    uint32_t ordinal;
    size_t stride;
    int error;

    if (range == NULL)
        return -EINVAL;
    if (owner >= max_peers)
        return -EINVAL;
    if (target >= max_peers)
        return -EINVAL;
    if (owner == target)
        return -EINVAL;

    error = ivc_lane_stride(max_peers, output_size, &stride);
    if (error != 0)
        return error;

    ordinal = target;
    if (target > owner)
        ordinal--;
    if ((size_t)ordinal > SIZE_MAX / stride)
        return -EOVERFLOW;

    result.offset = (size_t)ordinal * stride;
    result.length = stride;
    if (stride > output_size || result.offset > output_size - stride)
        return -ERANGE;
    *range = result;
    return 0;
}

static inline int ivc_lane_payload_range(uint32_t owner, uint32_t target,
                                         uint32_t max_peers,
                                         size_t output_size,
                                         struct ivc_lane_range *range)
{
    struct ivc_lane_range lane;
    int error;

    if (range == NULL)
        return -EINVAL;
    error = ivc_lane_range(owner, target, max_peers, output_size, &lane);
    if (error != 0)
        return error;

    lane.offset += IVC_LANE_PAYLOAD_OFFSET;
    lane.length -= IVC_LANE_PAYLOAD_OFFSET;
    *range = lane;
    return 0;
}

#endif /* IVC_LANE_INTERNAL_H_ */
