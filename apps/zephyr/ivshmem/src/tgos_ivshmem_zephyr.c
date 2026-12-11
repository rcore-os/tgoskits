/*
 * SPDX-License-Identifier: Apache-2.0
 */

#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include <zephyr/device.h>
#include <zephyr/devicetree.h>
#include <zephyr/drivers/pcie/cap.h>
#include <zephyr/drivers/pcie/msi.h>
#include <zephyr/drivers/pcie/pcie.h>
#include <zephyr/kernel.h>
#include <zephyr/kernel/mm.h>
#include <zephyr/sw_isr_table.h>
#include <zephyr/sys/sys_io.h>

#include <ivshmem_lane_internal.h>

#include "tgos_ivshmem_backend.h"

#define TGOS_IVSHMEM_VENDOR_ID			0x1af4U
#define TGOS_IVSHMEM_DEVICE_ID			0x1110U
/* Revision 3 is the only admitted profile; the protocol selects the cache. */
#define TGOS_IVSHMEM_CLASS_REVISION			IVSHMEM_PCI_CLASS_REVISION_V3

#define TGOS_IVSHMEM_AXVISOR_CAP_ID			0x09U
#define TGOS_IVSHMEM_AXVISOR_CAP_LENGTH		36U
#define TGOS_IVSHMEM_AXVISOR_CAP_VERSION		IVSHMEM_TRANSPORT_CAP_VERSION
#define TGOS_IVSHMEM_AXVISOR_CAP_MAGIC		0x56495841U
#define TGOS_IVSHMEM_AXVISOR_PROTOCOL_NC		0x4000U
#define TGOS_IVSHMEM_AXVISOR_PROTOCOL_WB		0x4001U
#define TGOS_IVSHMEM_AXVISOR_FEATURE_MESSAGE_LANES	IVSHMEM_PCI_FEATURE_MESSAGE_LANES
/* Both required feature bits must be observed before the endpoint is admitted. */
#define TGOS_IVSHMEM_AXVISOR_REQUIRED_FEATURES				\
	(IVSHMEM_PCI_FEATURE_PEER_EPOCH | IVSHMEM_PCI_FEATURE_DOORBELL_BITMAP)
#define TGOS_IVSHMEM_AXVISOR_EPOCH_STRIDE		IVSHMEM_LANE_EPOCH_STRIDE

#define TGOS_IVSHMEM_REGISTER_BAR			0U
#define TGOS_IVSHMEM_MSIX_BAR			1U
#define TGOS_IVSHMEM_SHARED_BAR			2U
/* MSI-X capability fields and window masks. The message control word is the
 * upper half of the capability's first dword and encodes the vector count as
 * `vectors - 1`; the table and PBA dwords each hold a BAR-relative window
 * offset plus the BAR indicator (BIR). */
#define TGOS_IVSHMEM_MSIX_TABLE_SIZE_MASK		0x000007ffU
#define TGOS_IVSHMEM_MSIX_WINDOW_OFFSET_MASK	0xfffffff8U
#define TGOS_IVSHMEM_MSIX_TABLE_ENTRY_SIZE		16U

#define TGOS_IVSHMEM_PAGE_SIZE			IVSHMEM_LANE_ALIGNMENT
#define TGOS_IVSHMEM_STATE_TABLE_SIZE		TGOS_IVSHMEM_PAGE_SIZE
#define TGOS_IVSHMEM_MIN_PEERS			2U
#define TGOS_IVSHMEM_MAX_PEERS			IVSHMEM_LANE_MAX_PEERS
#define TGOS_IVSHMEM_LEGACY_PEERS			2U
#define TGOS_IVSHMEM_MESSAGE_CHANNEL_SIZE		IVSHMEM_LANE_MESSAGE_SIZE
#define TGOS_IVSHMEM_LANE_PAYLOAD_OFFSET		IVSHMEM_LANE_PAYLOAD_OFFSET
#define TGOS_IVSHMEM_MIN_SHARED_SIZE		0x00010000U
#define TGOS_IVSHMEM_MAX_SHARED_SIZE		0x10000000U

#define TGOS_IVSHMEM_PEER_ID_OFFSET			0x00U
#define TGOS_IVSHMEM_MAXIMUM_PEERS_OFFSET		0x04U
#define TGOS_IVSHMEM_INTERRUPT_CONTROL_OFFSET	0x08U
#define TGOS_IVSHMEM_DOORBELL_OFFSET		0x0cU
#define TGOS_IVSHMEM_DOORBELL_PEER_SHIFT		16U
#define TGOS_IVSHMEM_EVENT_STATUS_OFFSET		0x14U
#define TGOS_IVSHMEM_COMMON_SIZE_OFFSET		0x18U
#define TGOS_IVSHMEM_OUTPUT_SIZE_OFFSET		0x1cU
#define TGOS_IVSHMEM_NOTIFICATIONS_ENABLE		BIT(0)
/* Either a peer doorbell or a peer epoch change wakes this endpoint. */
#define TGOS_IVSHMEM_EVENT_STATUS_BITS					\
	(IVSHMEM_EVENT_STATUS_DOORBELL | IVSHMEM_EVENT_STATUS_PEER_EPOCH)
#define TGOS_IVSHMEM_CMD_INTX_DISABLE		0x00000400U
#define TGOS_IVSHMEM_BAR_PREFETCHABLE		BIT(3)
#define TGOS_IVSHMEM_CAPABILITY_SCAN_LIMIT		48U
#define TGOS_IVSHMEM_CONFIG_SIZE			256U
#define TGOS_IVSHMEM_CONFIG_DWORDS			(TGOS_IVSHMEM_CONFIG_SIZE / 4U)

BUILD_ASSERT(TGOS_IVSHMEM_LANE_PAYLOAD_OFFSET == 2U * TGOS_IVSHMEM_PAGE_SIZE,
	     "ivshmem lane payload must follow the two-page message channel");
BUILD_ASSERT(TGOS_IVSHMEM_MESSAGE_CHANNEL_SIZE <= TGOS_IVSHMEM_LANE_PAYLOAD_OFFSET,
	     "ivshmem Message V1 channel must fit before payload");
BUILD_ASSERT(IS_ENABLED(CONFIG_ARM64),
	     "TGOS_IVSHMEM requires the AArch64 MMU attribute set");
BUILD_ASSERT(DT_HAS_CHOSEN(zephyr_pcie_controller),
	     "TGOS_IVSHMEM requires a devicetree-selected PCIe host");
BUILD_ASSERT(
	DT_NODE_HAS_PROP(DT_CHOSEN(zephyr_pcie_controller), msi_parent),
	"TGOS_IVSHMEM requires the selected PCIe host to define msi-parent");
BUILD_ASSERT(
	DT_PROP_LEN(DT_CHOSEN(zephyr_pcie_controller), msi_parent) == 1,
	"TGOS_IVSHMEM requires a single PCIe host MSI parent");

K_MUTEX_DEFINE(tgos_ivshmem_api_mutex);
K_SEM_DEFINE(tgos_ivshmem_event_sem, 0, 1);

struct tgos_ivshmem_capability {
	uint32_t common_size;
	uint32_t output_size;
	uint32_t epoch_offset;
	uint32_t epoch_stride;
	uint32_t bar2_flags;
	uint32_t features;
	uint32_t max_peers;
};

struct tgos_ivshmem_scan_result {
	pcie_bdf_t bdf;
	size_t matches;
	int rejected_error;
	struct tgos_ivshmem_capability capability;
};

static struct tgos_ivshmem_capability transport;
static msi_vector_t msi_vector;
static uint8_t *registers;
static uint8_t *state_table;
static uint8_t *local_output;
static uint8_t *peer_outputs[TGOS_IVSHMEM_MAX_PEERS];
static uint8_t *peer_outputs_low;
static uint8_t *peer_outputs_high;
static uintptr_t local_epoch;
static uint32_t local_peer_id;
static uint32_t max_peers;
static size_t output_size;
static bool prepared;
static bool attempted;
static int prepare_error;

/*
 * Maps the transport protocol to the BAR2 cache policy. The PCI revision no
 * longer participates: discovery already required revision 3, and the
 * capability protocol word alone selects Normal non-cacheable (0x4000) or
 * Normal write-back (0x4001) shared memory.
 */
static bool decode_transport_policy(uint32_t protocol_and_padding,
				    uint32_t *bar2_flags)
{
	if ((protocol_and_padding >> 16) != 0U) {
		return false;
	}
	if (protocol_and_padding == TGOS_IVSHMEM_AXVISOR_PROTOCOL_NC) {
		*bar2_flags = K_MEM_ARM_NORMAL_NC;
		return true;
	}
	if (protocol_and_padding == TGOS_IVSHMEM_AXVISOR_PROTOCOL_WB) {
		*bar2_flags = K_MEM_CACHE_WB;
		return true;
	}

	return false;
}

static int read_axvisor_capability(pcie_bdf_t bdf,
				   struct tgos_ivshmem_capability *result)
{
	uint32_t command = pcie_conf_read(bdf, PCIE_CONF_CMDSTAT);
	uint32_t pointer;

	if ((command & PCIE_CONF_CMDSTAT_CAPS) == 0U) {
		return -ENODEV;
	}

	pointer = PCIE_CONF_CAPPTR_FIRST(
		pcie_conf_read(bdf, PCIE_CONF_CAPPTR));
	for (uint32_t visited = 0U;
	     pointer != 0U && visited < TGOS_IVSHMEM_CAPABILITY_SCAN_LIMIT;
	     visited++) {
		uint32_t capability_offset;
		uint32_t header;
		uint32_t next;

		if (pointer >= TGOS_IVSHMEM_CONFIG_DWORDS) {
			return -EPROTO;
		}
		header = pcie_conf_read(bdf, pointer);
		next = PCIE_CONF_CAP_NEXT(header);
		capability_offset = pointer * 4U;

		if (PCIE_CONF_CAP_ID(header) == TGOS_IVSHMEM_AXVISOR_CAP_ID) {
			uint32_t length = (header >> 16) & 0xffU;
			uint32_t version = (header >> 24) & 0xffU;
			uint32_t magic;
			uint32_t protocol;
			uint32_t features;
			uint32_t epoch_offset;
			uint32_t epoch_stride;
			uint32_t common_size;
			uint32_t advertised_output_size;
			uint32_t max_peers;
			uint32_t bar2_flags;

			if (version != TGOS_IVSHMEM_AXVISOR_CAP_VERSION ||
			    length != TGOS_IVSHMEM_AXVISOR_CAP_LENGTH ||
			    capability_offset > TGOS_IVSHMEM_CONFIG_SIZE ||
			    length > TGOS_IVSHMEM_CONFIG_SIZE - capability_offset) {
				return -EPROTO;
			}

			magic = pcie_conf_read(bdf, pointer + 1U);
			protocol = pcie_conf_read(bdf, pointer + 2U);
			features = pcie_conf_read(bdf, pointer + 3U);
			epoch_offset = pcie_conf_read(bdf, pointer + 4U);
			epoch_stride = pcie_conf_read(bdf, pointer + 5U);
			common_size = pcie_conf_read(bdf, pointer + 6U);
			advertised_output_size =
				pcie_conf_read(bdf, pointer + 7U);
			max_peers = pcie_conf_read(bdf, pointer + 8U);

			if (!decode_transport_policy(protocol, &bar2_flags)) {
				return -EPROTO;
			}
			if (magic != TGOS_IVSHMEM_AXVISOR_CAP_MAGIC ||
			    (features & TGOS_IVSHMEM_AXVISOR_REQUIRED_FEATURES) !=
				    TGOS_IVSHMEM_AXVISOR_REQUIRED_FEATURES ||
			    (common_size % TGOS_IVSHMEM_PAGE_SIZE) != 0U ||
			    (bar2_flags == K_MEM_CACHE_WB &&
			     common_size != 0U) ||
			    advertised_output_size == 0U ||
			    (advertised_output_size % TGOS_IVSHMEM_PAGE_SIZE) !=
				    0U) {
				return -EPROTO;
			}
			if (max_peers < TGOS_IVSHMEM_MIN_PEERS ||
			    max_peers > TGOS_IVSHMEM_MAX_PEERS) {
				return -EOPNOTSUPP;
			}
			if (epoch_offset != ivshmem_lane_epoch_base(max_peers) ||
			    epoch_stride != TGOS_IVSHMEM_AXVISOR_EPOCH_STRIDE ||
			    ((uint64_t)max_peers * sizeof(uint32_t) >
			     epoch_offset) ||
			    ((uint64_t)epoch_offset +
			     (uint64_t)(max_peers - 1U) * epoch_stride +
			     sizeof(uint64_t) >
			     TGOS_IVSHMEM_STATE_TABLE_SIZE)) {
				return -EPROTO;
			}
			if ((features &
			     TGOS_IVSHMEM_AXVISOR_FEATURE_MESSAGE_LANES) != 0U) {
				size_t stride;

				if (common_size != 0U ||
				    max_peers < IVSHMEM_LANE_MIN_PEERS ||
				    ivshmem_lane_stride(max_peers,
						    advertised_output_size,
						    &stride) != 0 ||
				    (uint64_t)(max_peers - 1U) *
						    IVSHMEM_LANE_PAYLOAD_OFFSET >
					    advertised_output_size) {
					return -EOPNOTSUPP;
				}
			} else if (max_peers != TGOS_IVSHMEM_LEGACY_PEERS ||
				   advertised_output_size <
					   TGOS_IVSHMEM_MESSAGE_CHANNEL_SIZE) {
				/* Without lanes the only admitted shape is the pair. */
				return -EOPNOTSUPP;
			}

			result->common_size = common_size;
			result->output_size = advertised_output_size;
			result->epoch_offset = epoch_offset;
			result->epoch_stride = epoch_stride;
			result->bar2_flags = bar2_flags;
			result->features = features;
			result->max_peers = max_peers;
			return 0;
		}

		if (next == 0U || next == pointer) {
			break;
		}
		pointer = next;
	}

	return -ENODEV;
}

static int validate_bar_kind(pcie_bdf_t bdf, unsigned int bar,
			     bool prefetchable, bool allow_64)
{
	uint32_t value = pcie_conf_read(bdf, PCIE_CONF_BAR0 + bar);

	if (!PCIE_CONF_BAR_MEM(value)) {
		return -ENODEV;
	}
	if (!allow_64 && PCIE_CONF_BAR_64(value)) {
		return -EPROTO;
	}
	if (((value & TGOS_IVSHMEM_BAR_PREFETCHABLE) != 0U) != prefetchable) {
		return -EPROTO;
	}

	return 0;
}

static bool ranges_overlap(const struct pcie_bar *left,
			   const struct pcie_bar *right)
{
	if (left->size > UINTPTR_MAX - left->phys_addr ||
	    right->size > UINTPTR_MAX - right->phys_addr) {
		return true;
	}

	return left->phys_addr < right->phys_addr + right->size &&
	       right->phys_addr < left->phys_addr + left->size;
}

static bool checked_phys_add(uintptr_t base, size_t offset,
			     uintptr_t *result)
{
	if (offset > UINTPTR_MAX - base) {
		return false;
	}

	*result = base + offset;
	return true;
}

static int map_region(uintptr_t physical, size_t size, uint32_t flags,
		      uint8_t **mapped)
{
	uint8_t *address = NULL;

	k_mem_map_phys_bare(&address, physical, size, flags);
	if (address == NULL) {
		return -ENOMEM;
	}

	*mapped = address;
	return 0;
}

static void unmap_region(uint8_t *mapped, size_t size)
{
	if (mapped != NULL) {
		k_mem_unmap_phys_bare(mapped, size);
	}
}

/*
 * Proves the BAR1 MSI-X table and PBA windows during admission, before
 * anything programs them.
 *
 * This client never maps BAR1: the Zephyr PCIe host owns the table and PBA.
 * It still proves the windows the host will program, because an endpoint whose
 * table or PBA does not sit inside its own BAR cannot deliver the doorbell
 * vector. Both BAR indicators must select BAR1, the vector count in the
 * message control word sizes the table and PBA, and both windows must stay
 * inside the assigned BAR1 range without overlapping each other.
 */
static int validate_msix_bar(pcie_bdf_t bdf)
{
	struct pcie_bar bar1;
	uint32_t capability = pcie_get_cap(bdf, PCI_CAP_ID_MSIX);
	uint32_t control;
	uint32_t table;
	uint32_t pba;
	uint32_t entries;
	uint64_t table_start;
	uint64_t table_end;
	uint64_t pba_start;
	uint64_t pba_end;

	if (capability == 0U) {
		return -ENODEV;
	}
	/* The platform already resolves the BAR1 aperture; reuse it instead of
	 * re-deriving a range from the BAR registers. */
	if (!pcie_get_mbar(bdf, TGOS_IVSHMEM_MSIX_BAR, &bar1)) {
		return -ENODEV;
	}

	control = pcie_conf_read(bdf, capability) >> 16;
	table = pcie_conf_read(bdf, capability + PCIE_MSIX_TR);
	pba = pcie_conf_read(bdf, capability + PCIE_MSIX_PBA);
	if ((table & PCIE_MSIX_TR_BIR) != TGOS_IVSHMEM_MSIX_BAR ||
	    (pba & PCIE_MSIX_PBA_BIR) != TGOS_IVSHMEM_MSIX_BAR) {
		return -EPROTO;
	}

	/* The encoded table size is `vectors - 1`, so the advertised vector
	 * count is always at least one and always sizes a non-empty table. */
	entries = (control & TGOS_IVSHMEM_MSIX_TABLE_SIZE_MASK) + 1U;
	table_start = (uint64_t)(table & TGOS_IVSHMEM_MSIX_WINDOW_OFFSET_MASK);
	table_end = table_start +
		    (uint64_t)entries * TGOS_IVSHMEM_MSIX_TABLE_ENTRY_SIZE;
	pba_start = (uint64_t)(pba & TGOS_IVSHMEM_MSIX_WINDOW_OFFSET_MASK);
	pba_end = pba_start + ((uint64_t)entries + 7U) / 8U;
	if (table_end > (uint64_t)bar1.size || pba_end > (uint64_t)bar1.size ||
	    (table_start < pba_end && pba_start < table_end)) {
		return -EPROTO;
	}

	return 0;
}

static int read_strict_profile(pcie_bdf_t bdf,
			       struct tgos_ivshmem_capability *capability)
{
	uint32_t class_revision = pcie_conf_read(bdf, PCIE_CONF_CLASSREV);
	int result;

	/* A revision mismatch is another device, never a silently bound one. */
	if (class_revision != TGOS_IVSHMEM_CLASS_REVISION) {
		return -ENODEV;
	}
	result = read_axvisor_capability(bdf, capability);
	if (result != 0) {
		return result;
	}
	result = validate_bar_kind(bdf, TGOS_IVSHMEM_REGISTER_BAR, false, false);
	if (result != 0) {
		return result;
	}
	result = validate_bar_kind(bdf, TGOS_IVSHMEM_MSIX_BAR, false, false);
	if (result != 0) {
		return result;
	}
	result = validate_bar_kind(bdf, TGOS_IVSHMEM_SHARED_BAR, true, true);
	if (result != 0) {
		return result;
	}
	return validate_msix_bar(bdf);
}

static bool scan_endpoint(pcie_bdf_t bdf, pcie_id_t id, void *context)
{
	struct tgos_ivshmem_scan_result *result = context;
	struct tgos_ivshmem_capability capability;
	int error;

	if (id != PCIE_ID(TGOS_IVSHMEM_VENDOR_ID, TGOS_IVSHMEM_DEVICE_ID)) {
		return true;
	}
	error = read_strict_profile(bdf, &capability);
	if (error != 0) {
		if (error == -EOPNOTSUPP && result->matches == 0U &&
		    result->rejected_error == 0) {
			result->rejected_error = error;
		}
		return true;
	}

	if (result->matches == 0U) {
		result->bdf = bdf;
		result->capability = capability;
	}
	result->matches++;

	/* Stop after proving that the provisioned endpoint is not unique. */
	return result->matches < 2U;
}

static void signal_event(const void *parameter)
{
	ARG_UNUSED(parameter);
	k_sem_give(&tgos_ivshmem_event_sem);
}

static int configure_msix(pcie_bdf_t bdf)
{
	unsigned int key;
	int result = -EIO;
	uint8_t vectors;

	key = irq_lock();
	vectors = pcie_msi_vectors_allocate(
		bdf, CONFIG_TGOS_IVSHMEM_MSI_PRIORITY, &msi_vector, 1U);
	if (vectors != 1U) {
		goto out;
	}
	if (msi_vector.arch.irq - CONFIG_GEN_IRQ_START_VECTOR >= IRQ_TABLE_SIZE) {
		result = -ENOSPC;
		goto out;
	}

	if (!pcie_msi_vector_connect(bdf, &msi_vector, signal_event, NULL,
				     0U)) {
		goto out;
	}

	if (!pcie_msi_enable(bdf, &msi_vector, 1U, 0U)) {
		goto out;
	}

	result = 0;
out:
	irq_unlock(key);
	return result;
}

static int profile_lane_range(uint32_t owner, uint32_t target,
			      struct ivshmem_lane_range *range)
{
	if (range == NULL || owner >= max_peers || target >= max_peers ||
	    owner == target) {
		return -EINVAL;
	}
	if (max_peers == TGOS_IVSHMEM_LEGACY_PEERS) {
		range->offset = 0U;
		range->length = output_size;
		return 0;
	}

	return ivshmem_lane_range(owner, target, max_peers, output_size, range);
}

static int fill_platform_view(uint16_t target_peer,
			      struct tgos_ivshmem_platform_view *view)
{
	struct ivshmem_lane_range local_lane;
	struct ivshmem_lane_range peer_lane;
	size_t peer_epoch_offset;
	uintptr_t peer_epoch;
	int result;

	if (!prepared) {
		return prepare_error == 0 ? -ENODEV : prepare_error;
	}
	if (view == NULL) {
		return -EINVAL;
	}
	if (target_peer >= max_peers || target_peer == local_peer_id) {
		return -EINVAL;
	}
	if (peer_outputs[target_peer] == NULL) {
		return -ENODEV;
	}

	result = profile_lane_range(local_peer_id, target_peer, &local_lane);
	if (result != 0) {
		return -EPROTO;
	}
	result = profile_lane_range(target_peer, local_peer_id, &peer_lane);
	if (result != 0) {
		return -EPROTO;
	}
	if (local_lane.length != peer_lane.length) {
		return -EPROTO;
	}
	peer_epoch_offset = (size_t)transport.epoch_offset +
			    (size_t)target_peer * transport.epoch_stride;
	peer_epoch = (uintptr_t)state_table + peer_epoch_offset;

	view->local_output = (uintptr_t)local_output + local_lane.offset;
	view->peer_output =
		(uintptr_t)peer_outputs[target_peer] + peer_lane.offset;
	view->local_epoch = local_epoch;
	view->peer_epoch = peer_epoch;
	view->lane_size = local_lane.length;
	view->output_size = output_size;
	view->max_peers = max_peers;
	return 0;
}

static int prepare_once(void)
{
	const struct device *host =
		DEVICE_DT_GET(DT_CHOSEN(zephyr_pcie_controller));
	const struct device *msi_parent = DEVICE_DT_GET(
		DT_PHANDLE(DT_CHOSEN(zephyr_pcie_controller), msi_parent));
	struct tgos_ivshmem_scan_result scan = {
		.bdf = PCIE_BDF_NONE,
		.matches = 0U,
	};
	struct pcie_scan_opt options = {
		.bus = 0U,
		.cb = scan_endpoint,
		.cb_data = &scan,
		.flags = PCIE_SCAN_RECURSIVE,
	};
	struct pcie_bar bar0;
	struct pcie_bar bar1;
	struct pcie_bar bar2;
	uintptr_t local_physical;
	uintptr_t peer_outputs_high_physical;
	uintptr_t peer_outputs_low_physical;
	size_t outputs_offset;
	size_t local_output_offset;
	size_t peer_outputs_high_offset;
	size_t peer_outputs_low_size = 0;
	size_t peer_outputs_high_size = 0;
	size_t epoch_offset;
	size_t required;
	size_t output_bytes;
	uint32_t peer_id;
	uint32_t advertised_max_peers;
	uint32_t common_size;
	uint32_t bar_output_size;
	uint32_t peer;
	int result;

	if (!device_is_ready(host) || !device_is_ready(msi_parent)) {
		return -ENODEV;
	}

	result = pcie_scan(&options);
	if (result != 0) {
		return result;
	}
	if (scan.matches != 1U) {
		return scan.matches == 0U && scan.rejected_error != 0 ?
		       scan.rejected_error :
		       -ENODEV;
	}
	transport = scan.capability;

	if (!pcie_get_mbar(scan.bdf, TGOS_IVSHMEM_REGISTER_BAR, &bar0) ||
	    !pcie_get_mbar(scan.bdf, TGOS_IVSHMEM_MSIX_BAR, &bar1) ||
	    !pcie_get_mbar(scan.bdf, TGOS_IVSHMEM_SHARED_BAR, &bar2)) {
		return -ENODEV;
	}
	if (bar0.size < TGOS_IVSHMEM_PAGE_SIZE ||
	    bar2.size < TGOS_IVSHMEM_MIN_SHARED_SIZE ||
	    bar2.size > TGOS_IVSHMEM_MAX_SHARED_SIZE ||
	    (bar2.phys_addr % TGOS_IVSHMEM_PAGE_SIZE) != 0U ||
	    ranges_overlap(&bar0, &bar1) || ranges_overlap(&bar0, &bar2) ||
	    ranges_overlap(&bar1, &bar2)) {
		return -EPROTO;
	}

	common_size = transport.common_size;
	output_bytes = transport.output_size;
	outputs_offset = TGOS_IVSHMEM_STATE_TABLE_SIZE + common_size;
	if ((size_t)transport.max_peers >
	    (SIZE_MAX - outputs_offset) / output_bytes) {
		return -EOVERFLOW;
	}
	required = outputs_offset +
		   output_bytes * (size_t)transport.max_peers;
	if (required > bar2.size) {
		return -EPROTO;
	}

	pcie_set_cmd(scan.bdf,
		     PCIE_CONF_CMDSTAT_MEM | PCIE_CONF_CMDSTAT_MASTER, true);
	pcie_set_cmd(scan.bdf, TGOS_IVSHMEM_CMD_INTX_DISABLE, false);

	result = map_region(bar0.phys_addr, bar0.size,
			    K_MEM_CACHE_NONE | K_MEM_PERM_RW, &registers);
	if (result != 0) {
		goto disable_decode;
	}

	peer_id = sys_read32((mm_reg_t)(uintptr_t)
			     (registers + TGOS_IVSHMEM_PEER_ID_OFFSET));
	advertised_max_peers =
		sys_read32((mm_reg_t)(uintptr_t)
			   (registers + TGOS_IVSHMEM_MAXIMUM_PEERS_OFFSET));
	common_size = sys_read32((mm_reg_t)(uintptr_t)
				 (registers + TGOS_IVSHMEM_COMMON_SIZE_OFFSET));
	bar_output_size =
		sys_read32((mm_reg_t)(uintptr_t)
			   (registers + TGOS_IVSHMEM_OUTPUT_SIZE_OFFSET));
	if (advertised_max_peers != transport.max_peers ||
	    peer_id >= advertised_max_peers ||
	    common_size != transport.common_size ||
	    bar_output_size != transport.output_size) {
		result = -EPROTO;
		goto disable_decode;
	}

	local_peer_id = peer_id;
	max_peers = advertised_max_peers;
	output_size = output_bytes;

	if ((size_t)peer_id > (SIZE_MAX - outputs_offset) / output_size) {
		result = -EOVERFLOW;
		goto disable_decode;
	}
	local_output_offset = outputs_offset + (size_t)peer_id * output_size;
	if (local_output_offset > required ||
	    output_size > required - local_output_offset) {
		result = -EPROTO;
		goto disable_decode;
	}
	peer_outputs_low_size = local_output_offset - outputs_offset;
	peer_outputs_high_offset = local_output_offset + output_size;
	peer_outputs_high_size = required - peer_outputs_high_offset;
	if (!checked_phys_add(bar2.phys_addr, outputs_offset,
			      &peer_outputs_low_physical) ||
	    !checked_phys_add(bar2.phys_addr, local_output_offset,
			      &local_physical) ||
	    !checked_phys_add(bar2.phys_addr, peer_outputs_high_offset,
			      &peer_outputs_high_physical)) {
		result = -EOVERFLOW;
		goto disable_decode;
	}

	epoch_offset = transport.epoch_offset +
		       (size_t)peer_id * transport.epoch_stride;
	if (epoch_offset > TGOS_IVSHMEM_STATE_TABLE_SIZE - sizeof(uint64_t)) {
		result = -EPROTO;
		goto disable_decode;
	}
	for (peer = 0U; peer < max_peers; peer++) {
		size_t epoch_offset = (size_t)transport.epoch_offset +
				      (size_t)peer * transport.epoch_stride;

		if (epoch_offset >
		    TGOS_IVSHMEM_STATE_TABLE_SIZE - sizeof(uint64_t)) {
			result = -EPROTO;
			goto disable_decode;
		}
	}

	/* BAR2 is CPU-owned shared RAM. Apply the capability-selected cache
	 * policy to every mapping. The low and high read-only windows exclude
	 * this peer's owner output, so the local RW mapping never aliases another
	 * output mapping and all aliases use the same cache policy.
	 */
	result = map_region(bar2.phys_addr, TGOS_IVSHMEM_STATE_TABLE_SIZE,
			    transport.bar2_flags, &state_table);
	if (result != 0) {
		goto disable_decode;
	}
	result = map_region(local_physical, output_size,
			    transport.bar2_flags | K_MEM_PERM_RW,
			    &local_output);
	if (result != 0) {
		goto disable_decode;
	}
	if (peer_outputs_low_size != 0U) {
		result = map_region(peer_outputs_low_physical,
				    peer_outputs_low_size,
				    transport.bar2_flags, &peer_outputs_low);
		if (result != 0) {
			goto disable_decode;
		}
	}
	if (peer_outputs_high_size != 0U) {
		result = map_region(peer_outputs_high_physical,
				    peer_outputs_high_size,
				    transport.bar2_flags, &peer_outputs_high);
		if (result != 0) {
			goto disable_decode;
		}
	}
	for (peer = 0U; peer < max_peers; peer++) {
		if (peer == local_peer_id) {
			continue;
		}
		peer_outputs[peer] =
			peer < local_peer_id
				? peer_outputs_low + (size_t)peer * output_size
				: peer_outputs_high +
					  (size_t)(peer - local_peer_id - 1U) *
						  output_size;
	}

	local_epoch = (uintptr_t)state_table + epoch_offset;
	if ((local_epoch & (sizeof(uint64_t) - 1U)) != 0U) {
		result = -EPROTO;
		goto disable_decode;
	}

	result = configure_msix(scan.bdf);
	if (result != 0) {
		goto disable_decode;
	}

	k_sem_reset(&tgos_ivshmem_event_sem);
	sys_write32(TGOS_IVSHMEM_EVENT_STATUS_BITS,
		    (mm_reg_t)(uintptr_t)
			    (registers + TGOS_IVSHMEM_EVENT_STATUS_OFFSET));

	prepared = true;
	return 0;

disable_decode:
	for (peer = 0U; peer < TGOS_IVSHMEM_MAX_PEERS; peer++) {
		peer_outputs[peer] = NULL;
	}
	unmap_region(peer_outputs_low, peer_outputs_low_size);
	unmap_region(peer_outputs_high, peer_outputs_high_size);
	unmap_region(local_output, output_size);
	unmap_region(state_table, TGOS_IVSHMEM_STATE_TABLE_SIZE);
	unmap_region(registers, bar0.size);
	local_output = NULL;
	peer_outputs_low = NULL;
	peer_outputs_high = NULL;
	state_table = NULL;
	registers = NULL;
	local_epoch = 0;
	pcie_set_cmd(scan.bdf,
		     PCIE_CONF_CMDSTAT_MEM | PCIE_CONF_CMDSTAT_MASTER, false);
	return result;
}

int tgos_ivshmem_backend_lock(void)
{
	int result;

	if (k_is_in_isr()) {
		return -EWOULDBLOCK;
	}

	result = k_mutex_lock(&tgos_ivshmem_api_mutex, K_FOREVER);
	return result < 0 ? result : 0;
}

void tgos_ivshmem_backend_unlock(void)
{
	(void)k_mutex_unlock(&tgos_ivshmem_api_mutex);
}

static int ensure_prepared(void)
{
	int result;

	if (prepared) {
		return 0;
	}
	if (attempted) {
		return prepare_error;
	}

	attempted = true;
	result = prepare_once();
	if (result != 0) {
		prepare_error = result;
		return result;
	}

	return 0;
}

int tgos_ivshmem_backend_device_info(uint16_t *local, uint16_t *peer_count)
{
	int result;

	if (local == NULL || peer_count == NULL) {
		return -EINVAL;
	}

	result = ensure_prepared();
	if (result != 0) {
		return result;
	}

	*local = (uint16_t)local_peer_id;
	*peer_count = (uint16_t)max_peers;
	return 0;
}

int tgos_ivshmem_backend_prepare_peer(
	uint16_t target_peer, struct tgos_ivshmem_platform_view *view)
{
	int result;

	if (view == NULL) {
		return -EINVAL;
	}

	result = ensure_prepared();
	if (result != 0) {
		return result;
	}

	return fill_platform_view(target_peer, view);
}

int tgos_ivshmem_backend_legacy_peer(uint16_t *target_peer)
{
	int result;

	if (target_peer == NULL) {
		return -EINVAL;
	}

	result = ensure_prepared();
	if (result != 0) {
		return result;
	}
	if (max_peers != TGOS_IVSHMEM_LEGACY_PEERS) {
		return -EDESTADDRREQ;
	}

	*target_peer = (uint16_t)(local_peer_id ^ 1U);
	return 0;
}

int tgos_ivshmem_backend_enable_interrupts(void)
{
	if (!prepared || registers == NULL) {
		return -ENODEV;
	}

	sys_write32(TGOS_IVSHMEM_NOTIFICATIONS_ENABLE,
		    (mm_reg_t)(uintptr_t)
			    (registers + TGOS_IVSHMEM_INTERRUPT_CONTROL_OFFSET));
	return 0;
}

void tgos_ivshmem_backend_disable_interrupts(void)
{
	if (!prepared || registers == NULL) {
		return;
	}

	sys_write32(0U, (mm_reg_t)(uintptr_t)
			      (registers + TGOS_IVSHMEM_INTERRUPT_CONTROL_OFFSET));
}

void tgos_ivshmem_backend_reset_event(void)
{
	k_sem_reset(&tgos_ivshmem_event_sem);
	if (prepared && registers != NULL) {
		sys_write32(TGOS_IVSHMEM_EVENT_STATUS_BITS,
			    (mm_reg_t)(uintptr_t)
				    (registers +
				     TGOS_IVSHMEM_EVENT_STATUS_OFFSET));
	}
}

void tgos_ivshmem_backend_take_events(void)
{
	uint32_t pending;

	if (!prepared || registers == NULL) {
		return;
	}

	pending = sys_read32((mm_reg_t)(uintptr_t)
			     (registers + TGOS_IVSHMEM_EVENT_STATUS_OFFSET)) &
		  TGOS_IVSHMEM_EVENT_STATUS_BITS;
	if (pending != 0U) {
		sys_write32(pending, (mm_reg_t)(uintptr_t)
					     (registers +
					      TGOS_IVSHMEM_EVENT_STATUS_OFFSET));
	}
}

int tgos_ivshmem_backend_wait_event(int32_t timeout_ms)
{
	k_timeout_t timeout;
	int result;

	if (!prepared) {
		return -ENODEV;
	}

	if (timeout_ms < 0) {
		timeout = K_FOREVER;
	} else if (timeout_ms == 0) {
		timeout = K_NO_WAIT;
	} else {
		timeout = K_MSEC(timeout_ms);
	}

	result = k_sem_take(&tgos_ivshmem_event_sem, timeout);
	if (result == -EAGAIN || result == -EBUSY) {
		return -EAGAIN;
	}
	return result < 0 ? result : 0;
}

int64_t tgos_ivshmem_backend_now_ms(void)
{
	return k_uptime_get();
}

int tgos_ivshmem_backend_take_doorbell_sources(uint32_t *sources)
{
	if (sources == NULL) {
		return -EINVAL;
	}
	if (!prepared || registers == NULL) {
		return -ENODEV;
	}

	for (uint32_t index = 0U; index < IVSHMEM_DOORBELL_BITMAP_WORDS;
	     index++) {
		sources[index] = sys_read32(
			(mm_reg_t)(uintptr_t)(registers +
					     IVSHMEM_DOORBELL_BITMAP_OFFSET +
					     index * sizeof(uint32_t)));
	}
	/*
	 * Write-one-to-clear exactly the observed snapshot so a peer that rings
	 * between the read and this write keeps its new bit for the next call.
	 */
	for (uint32_t index = 0U; index < IVSHMEM_DOORBELL_BITMAP_WORDS;
	     index++) {
		if (sources[index] != 0U) {
			sys_write32(sources[index],
				    (mm_reg_t)(uintptr_t)(registers +
							 IVSHMEM_DOORBELL_BITMAP_OFFSET +
							 index *
								 sizeof(uint32_t)));
		}
	}
	return 0;
}

int tgos_ivshmem_backend_epochs(
	uint16_t target_peer, uint64_t *local, uint64_t *peer)
{
	size_t peer_offset;
	uintptr_t peer_epoch;

	if (!prepared || registers == NULL || local == NULL || peer == NULL) {
		return -ENODEV;
	}
	if (target_peer >= max_peers || target_peer == local_peer_id) {
		return -EINVAL;
	}
	peer_offset = (size_t)transport.epoch_offset +
		      (size_t)target_peer * transport.epoch_stride;
	peer_epoch = (uintptr_t)state_table + peer_offset;

	*local = __atomic_load_n((const uint64_t *)local_epoch,
				 __ATOMIC_ACQUIRE);
	*peer = __atomic_load_n((const uint64_t *)peer_epoch,
				__ATOMIC_ACQUIRE);
	return 0;
}

int tgos_ivshmem_backend_ring_peer(uint16_t target_peer)
{
	if (!prepared || registers == NULL) {
		return -ENODEV;
	}
	if (target_peer >= max_peers || target_peer == local_peer_id) {
		return -EINVAL;
	}

	/*
	 * Publish all prior shared-memory writes before the device observes the
	 * doorbell. The host raises the endpoint event after this write.
	 */
	__atomic_thread_fence(__ATOMIC_SEQ_CST);
	/* Bits 31:16 select the target peer; bits 15:0 select the vector. */
	sys_write32((uint32_t)target_peer << TGOS_IVSHMEM_DOORBELL_PEER_SHIFT,
		    (mm_reg_t)(uintptr_t)
			    (registers + TGOS_IVSHMEM_DOORBELL_OFFSET));
	return 0;
}

void tgos_ivshmem_backend_abort(void)
{
	k_panic();
	__builtin_unreachable();
}
