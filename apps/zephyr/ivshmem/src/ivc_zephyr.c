/*
 * SPDX-License-Identifier: Apache-2.0
 */

#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include <ivc.h>
#include <zephyr/kernel.h>

#include "tgos_ivc_backend.h"
#include "tgos_ivc.h"

struct ivc {
	uint16_t peer_id;
};

static bool timeout_is_valid(int32_t timeout_ms)
{
	return timeout_ms >= 0 && timeout_ms <= IVC_MAX_TIMEOUT_MS;
}

int ivc_open(struct ivc **out)
{
	struct ivc *connection;
	uint16_t peer_id;
	int result;

	if (out == NULL) {
		return -EINVAL;
	}
	*out = NULL;

	result = tgos_ivc_backend_legacy_peer(&peer_id);
	if (result != 0) {
		return result;
	}

	connection = k_malloc(sizeof(*connection));
	if (connection == NULL) {
		return -ENOMEM;
	}

	result = tgos_ivc_open();
	if (result != 0) {
		k_free(connection);
		return result;
	}

	connection->peer_id = peer_id;
	*out = connection;
	return 0;
}

int ivc_list_peers(uint16_t *peers, size_t cap)
{
	return tgos_ivc_list_peers(peers, cap);
}

int ivc_open_peer(uint16_t peer_id, struct ivc **out)
{
	struct ivc *connection;
	int result;

	if (out == NULL) {
		return -EINVAL;
	}
	*out = NULL;

	connection = k_malloc(sizeof(*connection));
	if (connection == NULL) {
		return -ENOMEM;
	}

	result = tgos_ivc_open_peer(peer_id);
	if (result != 0) {
		k_free(connection);
		return result;
	}

	connection->peer_id = peer_id;
	*out = connection;
	return 0;
}

int ivc_send(struct ivc *connection, const void *data, size_t len,
	     int32_t timeout_ms)
{
	if (connection == NULL || data == NULL || len == 0U) {
		return -EINVAL;
	}
	if (len > IVC_MAX_RECORD_BYTES) {
		return -EMSGSIZE;
	}
	if (!timeout_is_valid(timeout_ms)) {
		return -EINVAL;
	}

	return tgos_ivc_send_peer(connection->peer_id, data, len, timeout_ms);
}

int ivc_recv(struct ivc *connection, void *buffer, size_t cap,
	     int32_t timeout_ms)
{
	int result;

	if (connection == NULL || buffer == NULL || cap == 0U) {
		return -EINVAL;
	}
	if (!timeout_is_valid(timeout_ms)) {
		return -EINVAL;
	}

	result = tgos_ivc_recv_record_peer(
		connection->peer_id, buffer, cap, timeout_ms);
	if (result > 0) {
		if ((size_t)result > IVC_MAX_RECORD_BYTES) {
			return -EMSGSIZE;
		}
		return result;
	}

	return result;
}

int ivc_write_shared(struct ivc *connection, uint32_t offset, uint32_t len,
		     int32_t timeout_ms, ivc_shared_write_fn fill,
		     void *context)
{
	if (connection == NULL || fill == NULL || len == 0U) {
		return -EINVAL;
	}
	if (!timeout_is_valid(timeout_ms)) {
		return -EINVAL;
	}

	return tgos_ivc_write_shared_peer(connection->peer_id, offset, len,
					 timeout_ms, fill, context);
}

int ivc_read_shared(struct ivc *connection, int32_t timeout_ms,
		    ivc_shared_read_fn consume, void *context)
{
	if (connection == NULL || consume == NULL) {
		return -EINVAL;
	}
	if (!timeout_is_valid(timeout_ms)) {
		return -EINVAL;
	}

	return tgos_ivc_read_shared_peer(connection->peer_id, timeout_ms,
					consume, context);
}

int ivc_close(struct ivc *connection)
{
	int result;

	if (connection == NULL) {
		return -EINVAL;
	}

	result = tgos_ivc_close_peer_result(connection->peer_id);
	k_free(connection);
	return result;
}
