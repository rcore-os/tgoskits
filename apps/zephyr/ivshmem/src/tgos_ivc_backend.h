/*
 * SPDX-License-Identifier: Apache-2.0
 */

#ifndef TGOS_IVC_BACKEND_H_
#define TGOS_IVC_BACKEND_H_

#include <stddef.h>
#include <stdint.h>

/*
 * Private bridge between the Zephyr platform adapter and the Rust static
 * library. These declarations are not part of the application-facing ABI.
 */
struct tgos_ivc_platform_view {
	uintptr_t local_output;
	uintptr_t peer_output;
	uintptr_t local_epoch;
	uintptr_t peer_epoch;
	size_t lane_size;
	/* Owner output geometry, so the Rust side can rebuild the lane layout. */
	size_t output_size;
	uint32_t max_peers;
};

int tgos_ivc_backend_lock(void);
void tgos_ivc_backend_unlock(void);

int tgos_ivc_backend_device_info(uint16_t *local_peer, uint16_t *max_peers);
int tgos_ivc_backend_prepare_peer(
	uint16_t target_peer, struct tgos_ivc_platform_view *view);
int tgos_ivc_backend_legacy_peer(uint16_t *target_peer);
int tgos_ivc_backend_enable_interrupts(void);
void tgos_ivc_backend_disable_interrupts(void);
void tgos_ivc_backend_reset_event(void);
void tgos_ivc_backend_take_events(void);
/*
 * Reads and clears the BAR0 doorbell-source bitmap. `sources` receives
 * IVSHMEM_DOORBELL_BITMAP_WORDS u32 words where bit `source % 32` of word
 * `source / 32` belongs to peer `source`. Returns 0, -EINVAL for a NULL
 * output, or -ENODEV before the endpoint is prepared.
 */
int tgos_ivc_backend_take_doorbell_sources(uint32_t *sources);
int tgos_ivc_backend_wait_event(int32_t timeout_ms);
int64_t tgos_ivc_backend_now_ms(void);
int tgos_ivc_backend_epochs(
	uint16_t target_peer, uint64_t *local, uint64_t *peer);
int tgos_ivc_backend_ring_peer(uint16_t target_peer);

/*
 * Private Rust entry points used by the unified C application ABI. The legacy
 * entry points keep the two-peer tgos_ivc_* contract. The peer entry points
 * select one independent Message V1 lane and are shared by opaque C handles.
 */
int tgos_ivc_list_peers(uint16_t *peers, size_t cap);
int tgos_ivc_open_peer(uint16_t peer_id);
int tgos_ivc_wait_ready_peer(uint16_t peer_id, int32_t timeout_ms);
int tgos_ivc_send_peer(
	uint16_t peer_id, const void *data, size_t len, int32_t timeout_ms);
int tgos_ivc_recv_peer(
	uint16_t peer_id, void *data, size_t cap, int32_t timeout_ms);
int tgos_ivc_close_peer_result(uint16_t peer_id);
int tgos_ivc_recv_record(void *data, size_t cap, int32_t timeout_ms);
int tgos_ivc_recv_record_peer(
	uint16_t peer_id, void *data, size_t cap, int32_t timeout_ms);
int tgos_ivc_close_result(void);
size_t tgos_ivc_payload_capacity_peer(uint16_t peer_id);
int tgos_ivc_write_payload_peer(
	uint16_t peer_id, size_t offset, const void *data, size_t len);
int tgos_ivc_read_payload_peer(
	uint16_t peer_id, size_t offset, void *data, size_t len);
int tgos_ivc_write_shared_peer(
	uint16_t peer_id, uint32_t offset, uint32_t len, int32_t timeout_ms,
	void (*fill)(void *bytes, size_t len, void *context), void *context);
int tgos_ivc_read_shared_peer(
	uint16_t peer_id, int32_t timeout_ms,
	void (*consume)(const void *bytes, size_t len, void *context),
	void *context);

__attribute__((noreturn)) void tgos_ivc_backend_abort(void);

#endif /* TGOS_IVC_BACKEND_H_ */
