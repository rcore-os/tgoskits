/*
 * SPDX-License-Identifier: Apache-2.0
 */

#ifndef TGOS_IVSHMEM_BACKEND_H_
#define TGOS_IVSHMEM_BACKEND_H_

#include <stddef.h>
#include <stdint.h>

/*
 * Private bridge between the Zephyr platform adapter and the Rust static
 * library. These declarations are not part of the application-facing ABI.
 */
struct tgos_ivshmem_platform_view {
	uintptr_t local_output;
	uintptr_t peer_output;
	uintptr_t local_epoch;
	uintptr_t peer_epoch;
	size_t lane_size;
	/* Owner output geometry, so the Rust side can rebuild the lane layout. */
	size_t output_size;
	uint32_t max_peers;
};

int tgos_ivshmem_backend_lock(void);
void tgos_ivshmem_backend_unlock(void);

int tgos_ivshmem_backend_device_info(uint16_t *local_peer, uint16_t *max_peers);
int tgos_ivshmem_backend_prepare_peer(
	uint16_t target_peer, struct tgos_ivshmem_platform_view *view);
int tgos_ivshmem_backend_legacy_peer(uint16_t *target_peer);
int tgos_ivshmem_backend_enable_interrupts(void);
void tgos_ivshmem_backend_disable_interrupts(void);
void tgos_ivshmem_backend_reset_event(void);
void tgos_ivshmem_backend_take_events(void);
/*
 * Reads and clears the BAR0 doorbell-source bitmap. `sources` receives
 * IVSHMEM_DOORBELL_BITMAP_WORDS u32 words where bit `source % 32` of word
 * `source / 32` belongs to peer `source`. Returns 0, -EINVAL for a NULL
 * output, or -ENODEV before the endpoint is prepared.
 */
int tgos_ivshmem_backend_take_doorbell_sources(uint32_t *sources);
int tgos_ivshmem_backend_wait_event(int32_t timeout_ms);
int64_t tgos_ivshmem_backend_now_ms(void);
int tgos_ivshmem_backend_epochs(
	uint16_t target_peer, uint64_t *local, uint64_t *peer);
int tgos_ivshmem_backend_ring_peer(uint16_t target_peer);

/*
 * Private Rust entry points used by the unified C application ABI. The legacy
 * entry points keep the two-peer tgos_ivshmem_* contract. The peer entry points
 * select one independent Message V1 lane and are shared by opaque C handles.
 */
int tgos_ivshmem_list_peers(uint16_t *peers, size_t cap);
int tgos_ivshmem_open_peer(uint16_t peer_id);
int tgos_ivshmem_wait_ready_peer(uint16_t peer_id, int32_t timeout_ms);
int tgos_ivshmem_send_peer(
	uint16_t peer_id, const void *data, size_t len, int32_t timeout_ms);
int tgos_ivshmem_recv_peer(
	uint16_t peer_id, void *data, size_t cap, int32_t timeout_ms);
int tgos_ivshmem_close_peer_result(uint16_t peer_id);
/*
 * Selects the peer notification path of one session. Zero silences the peer
 * doorbell and the endpoint event status registers so the session transfers
 * records only through the shared rings.
 */
int tgos_ivshmem_set_notify_peer(uint16_t peer_id, int enabled);
int tgos_ivshmem_recv_record(void *data, size_t cap, int32_t timeout_ms);
int tgos_ivshmem_recv_record_peer(
	uint16_t peer_id, void *data, size_t cap, int32_t timeout_ms);
int tgos_ivshmem_close_result(void);
size_t tgos_ivshmem_payload_capacity_peer(uint16_t peer_id);
int tgos_ivshmem_write_payload_peer(
	uint16_t peer_id, size_t offset, const void *data, size_t len);
int tgos_ivshmem_read_payload_peer(
	uint16_t peer_id, size_t offset, void *data, size_t len);
int tgos_ivshmem_write_shared_peer(
	uint16_t peer_id, uint32_t offset, uint32_t len, int32_t timeout_ms,
	void (*fill)(void *bytes, size_t len, void *context), void *context);
int tgos_ivshmem_read_shared_peer(
	uint16_t peer_id, int32_t timeout_ms,
	void (*consume)(const void *bytes, size_t len, void *context),
	void *context);

__attribute__((noreturn)) void tgos_ivshmem_backend_abort(void);

#endif /* TGOS_IVSHMEM_BACKEND_H_ */
