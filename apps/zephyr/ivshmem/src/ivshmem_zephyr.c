/*
 * SPDX-License-Identifier: Apache-2.0
 */

#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include <ivshmem.h>
#include <zephyr/kernel.h>

#include "tgos_ivshmem_backend.h"
#include "tgos_ivshmem.h"

struct ivshmem {
	uint16_t peer_id;
};

static bool timeout_is_valid(int32_t timeout_ms)
{
	return timeout_ms >= 0 && timeout_ms <= IVSHMEM_MAX_TIMEOUT_MS;
}

int ivshmem_open(struct ivshmem **out)
{
	struct ivshmem *connection;
	uint16_t peer_id;
	int result;

	if (out == NULL) {
		return -EINVAL;
	}
	*out = NULL;

	result = tgos_ivshmem_backend_legacy_peer(&peer_id);
	if (result != 0) {
		return result;
	}

	connection = k_malloc(sizeof(*connection));
	if (connection == NULL) {
		return -ENOMEM;
	}

	result = tgos_ivshmem_open();
	if (result != 0) {
		k_free(connection);
		return result;
	}

	connection->peer_id = peer_id;
	*out = connection;
	return 0;
}

int ivshmem_list_peers(uint16_t *peers, size_t cap)
{
	return tgos_ivshmem_list_peers(peers, cap);
}

int ivshmem_open_peer(uint16_t peer_id, struct ivshmem **out)
{
	struct ivshmem *connection;
	int result;

	if (out == NULL) {
		return -EINVAL;
	}
	*out = NULL;

	connection = k_malloc(sizeof(*connection));
	if (connection == NULL) {
		return -ENOMEM;
	}

	result = tgos_ivshmem_open_peer(peer_id);
	if (result != 0) {
		k_free(connection);
		return result;
	}

	connection->peer_id = peer_id;
	*out = connection;
	return 0;
}

int ivshmem_send(struct ivshmem *connection, const void *data, size_t len,
	     int32_t timeout_ms)
{
	if (connection == NULL || data == NULL || len == 0U) {
		return -EINVAL;
	}
	if (len > IVSHMEM_MAX_RECORD_BYTES) {
		return -EMSGSIZE;
	}
	if (!timeout_is_valid(timeout_ms)) {
		return -EINVAL;
	}

	return tgos_ivshmem_send_peer(connection->peer_id, data, len, timeout_ms);
}

int ivshmem_recv(struct ivshmem *connection, void *buffer, size_t cap,
	     int32_t timeout_ms)
{
	int result;

	if (connection == NULL || buffer == NULL || cap == 0U) {
		return -EINVAL;
	}
	if (!timeout_is_valid(timeout_ms)) {
		return -EINVAL;
	}

	result = tgos_ivshmem_recv_record_peer(
		connection->peer_id, buffer, cap, timeout_ms);
	if (result > 0) {
		if ((size_t)result > IVSHMEM_MAX_RECORD_BYTES) {
			return -EMSGSIZE;
		}
		return result;
	}

	return result;
}

int ivshmem_write_shared(struct ivshmem *connection, uint32_t offset, uint32_t len,
		     int32_t timeout_ms, ivshmem_shared_write_fn fill,
		     void *context)
{
	if (connection == NULL || fill == NULL || len == 0U) {
		return -EINVAL;
	}
	if (!timeout_is_valid(timeout_ms)) {
		return -EINVAL;
	}

	return tgos_ivshmem_write_shared_peer(connection->peer_id, offset, len,
					 timeout_ms, fill, context);
}

int ivshmem_read_shared(struct ivshmem *connection, int32_t timeout_ms,
		    ivshmem_shared_read_fn consume, void *context)
{
	if (connection == NULL || consume == NULL) {
		return -EINVAL;
	}
	if (!timeout_is_valid(timeout_ms)) {
		return -EINVAL;
	}

	return tgos_ivshmem_read_shared_peer(connection->peer_id, timeout_ms,
					consume, context);
}

int ivshmem_set_notify(struct ivshmem *connection, int enabled)
{
	if (connection == NULL) {
		return -EINVAL;
	}

	return tgos_ivshmem_set_notify_peer(connection->peer_id,
					    enabled != 0 ? 1 : 0);
}

int ivshmem_close(struct ivshmem *connection)
{
	int result;

	if (connection == NULL) {
		return -EINVAL;
	}

	result = tgos_ivshmem_close_peer_result(connection->peer_id);
	k_free(connection);
	return result;
}
