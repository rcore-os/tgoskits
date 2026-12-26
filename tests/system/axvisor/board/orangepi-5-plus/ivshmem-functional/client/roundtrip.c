/* SPDX-License-Identifier: Apache-2.0 */

#include "roundtrip.h"

#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#define BALLPICK_IVSHMEM_MAGIC 0x50494b42U
#define BALLPICK_IVSHMEM_VERSION 1U
#define BALLPICK_IVSHMEM_FLAGS_NONE 0U

#define BALLPICK_IVSHMEM_KIND_REQUEST 1U
#define BALLPICK_IVSHMEM_KIND_REPLY 2U
#define BALLPICK_IVSHMEM_KIND_FINISH 3U
#define BALLPICK_IVSHMEM_KIND_FINISH_ACK 4U

#define BALLPICK_IVSHMEM_WIRE_MAGIC_OFFSET 0U
#define BALLPICK_IVSHMEM_WIRE_VERSION_OFFSET 4U
#define BALLPICK_IVSHMEM_WIRE_KIND_OFFSET 6U
#define BALLPICK_IVSHMEM_WIRE_FLAGS_OFFSET 7U
#define BALLPICK_IVSHMEM_WIRE_SOURCE_OFFSET 8U
#define BALLPICK_IVSHMEM_WIRE_DESTINATION_OFFSET 10U
#define BALLPICK_IVSHMEM_WIRE_SEQUENCE_OFFSET 12U
#define BALLPICK_IVSHMEM_WIRE_IDENTITY_OFFSET 16U
#define BALLPICK_IVSHMEM_WIRE_PAYLOAD_LENGTH_OFFSET 20U
#define BALLPICK_IVSHMEM_WIRE_PAYLOAD_OFFSET 24U
#define BALLPICK_IVSHMEM_WIRE_CHECKSUM_OFFSET 44U

#define BALLPICK_IVSHMEM_PAYLOAD_BYTES 20U
#define BALLPICK_IVSHMEM_CHECKSUM_BYTES BALLPICK_IVSHMEM_WIRE_CHECKSUM_OFFSET
#define BALLPICK_IVSHMEM_IO_SLICE_MS 50

_Static_assert(BALLPICK_IVSHMEM_WIRE_CHECKSUM_OFFSET +
		       sizeof(uint32_t) ==
	       BALLPICK_IVSHMEM_WIRE_BYTES,
	       "wire layout must fill one IVSHMEM record");
_Static_assert(BALLPICK_IVSHMEM_WIRE_PAYLOAD_OFFSET +
		       BALLPICK_IVSHMEM_PAYLOAD_BYTES ==
	       BALLPICK_IVSHMEM_WIRE_CHECKSUM_OFFSET,
	       "payload must end at the checksum");

struct ballpick_ivshmem_wire {
	uint32_t magic;
	uint16_t version;
	uint8_t kind;
	uint8_t flags;
	uint16_t source;
	uint16_t destination;
	uint32_t sequence;
	uint32_t identity;
	uint32_t payload_length;
	uint8_t payload[BALLPICK_IVSHMEM_PAYLOAD_BYTES];
	uint32_t checksum;
};

enum ballpick_ivshmem_io_result {
	BALLPICK_IVSHMEM_IO_OK = 0,
	BALLPICK_IVSHMEM_IO_TIMEOUT = 1,
	BALLPICK_IVSHMEM_IO_CANCELED = 2,
	BALLPICK_IVSHMEM_IO_ERROR = 3,
};

struct ballpick_ivshmem_run_state {
	struct ivshmem *connection;
	const struct ballpick_ivshmem_runtime *runtime;
	uint16_t local_peer;
	uint16_t peer;
	enum ballpick_ivshmem_mode mode;
	int32_t timeout_ms;
	uint64_t started_us;
	uint64_t rtt_sum_us;
	int error;
};

static void put_u16_le(uint8_t *bytes, uint16_t value)
{
	bytes[0] = (uint8_t)value;
	bytes[1] = (uint8_t)(value >> 8U);
}

static void put_u32_le(uint8_t *bytes, uint32_t value)
{
	bytes[0] = (uint8_t)value;
	bytes[1] = (uint8_t)(value >> 8U);
	bytes[2] = (uint8_t)(value >> 16U);
	bytes[3] = (uint8_t)(value >> 24U);
}

static uint16_t get_u16_le(const uint8_t *bytes)
{
	return (uint16_t)bytes[0] | (uint16_t)((uint16_t)bytes[1] << 8U);
}

static uint32_t get_u32_le(const uint8_t *bytes)
{
	return (uint32_t)bytes[0] | ((uint32_t)bytes[1] << 8U) |
	       ((uint32_t)bytes[2] << 16U) | ((uint32_t)bytes[3] << 24U);
}

static uint32_t fnv1a32(const uint8_t *bytes, size_t length)
{
	uint32_t checksum = 2166136261U;

	for (size_t index = 0U; index < length; index++) {
		checksum ^= bytes[index];
		checksum *= 16777619U;
	}
	return checksum;
}

static uint32_t identity_for(uint16_t source, uint16_t destination)
{
	uint32_t identity = ((uint32_t)source << 16U) | destination;

	identity ^= identity >> 16U;
	identity *= 0x85ebca6bU;
	identity ^= identity >> 13U;
	return identity ^ 0x49564943U;
}

static void fill_payload(uint8_t *payload, uint16_t source, uint16_t destination,
			 uint32_t sequence, uint8_t kind)
{
	uint32_t state = 0x9e3779b9U ^ ((uint32_t)source << 16U) ^
			 destination ^ (sequence * 0xc2b2ae35U) ^
			 ((uint32_t)kind * 0x27d4eb2fU);

	if (state == 0U) {
		state = 0xa5c35a3cU;
	}
	for (size_t index = 0U; index < BALLPICK_IVSHMEM_PAYLOAD_BYTES; index++) {
		state ^= state << 13U;
		state ^= state >> 17U;
		state ^= state << 5U;
		payload[index] = (uint8_t)(state >> ((index % 4U) * 8U));
	}
}

static void encode_frame(uint8_t bytes[BALLPICK_IVSHMEM_WIRE_BYTES],
			 uint8_t kind, uint16_t source, uint16_t destination,
			 uint32_t sequence)
{
	memset(bytes, 0, BALLPICK_IVSHMEM_WIRE_BYTES);
	put_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_MAGIC_OFFSET, BALLPICK_IVSHMEM_MAGIC);
	put_u16_le(bytes + BALLPICK_IVSHMEM_WIRE_VERSION_OFFSET,
		   BALLPICK_IVSHMEM_VERSION);
	bytes[BALLPICK_IVSHMEM_WIRE_KIND_OFFSET] = kind;
	bytes[BALLPICK_IVSHMEM_WIRE_FLAGS_OFFSET] = BALLPICK_IVSHMEM_FLAGS_NONE;
	put_u16_le(bytes + BALLPICK_IVSHMEM_WIRE_SOURCE_OFFSET, source);
	put_u16_le(bytes + BALLPICK_IVSHMEM_WIRE_DESTINATION_OFFSET, destination);
	put_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_SEQUENCE_OFFSET, sequence);
	put_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_IDENTITY_OFFSET,
		   identity_for(source, destination));
	put_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_PAYLOAD_LENGTH_OFFSET,
		   BALLPICK_IVSHMEM_PAYLOAD_BYTES);
	fill_payload(bytes + BALLPICK_IVSHMEM_WIRE_PAYLOAD_OFFSET, source,
		     destination, sequence, kind);
	put_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_CHECKSUM_OFFSET,
		   fnv1a32(bytes, BALLPICK_IVSHMEM_CHECKSUM_BYTES));
}

static int decode_frame(const uint8_t bytes[BALLPICK_IVSHMEM_WIRE_BYTES],
			struct ballpick_ivshmem_wire *wire)
{
	uint8_t expected_payload[BALLPICK_IVSHMEM_PAYLOAD_BYTES];

	wire->magic = get_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_MAGIC_OFFSET);
	wire->version = get_u16_le(bytes + BALLPICK_IVSHMEM_WIRE_VERSION_OFFSET);
	wire->kind = bytes[BALLPICK_IVSHMEM_WIRE_KIND_OFFSET];
	wire->flags = bytes[BALLPICK_IVSHMEM_WIRE_FLAGS_OFFSET];
	wire->source = get_u16_le(bytes + BALLPICK_IVSHMEM_WIRE_SOURCE_OFFSET);
	wire->destination =
		get_u16_le(bytes + BALLPICK_IVSHMEM_WIRE_DESTINATION_OFFSET);
	wire->sequence = get_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_SEQUENCE_OFFSET);
	wire->identity = get_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_IDENTITY_OFFSET);
	wire->payload_length =
		get_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_PAYLOAD_LENGTH_OFFSET);
	memcpy(wire->payload, bytes + BALLPICK_IVSHMEM_WIRE_PAYLOAD_OFFSET,
	       sizeof(wire->payload));
	wire->checksum = get_u32_le(bytes + BALLPICK_IVSHMEM_WIRE_CHECKSUM_OFFSET);

	if (wire->magic != BALLPICK_IVSHMEM_MAGIC ||
	    wire->version != BALLPICK_IVSHMEM_VERSION ||
	    (wire->kind != BALLPICK_IVSHMEM_KIND_REQUEST &&
	     wire->kind != BALLPICK_IVSHMEM_KIND_REPLY &&
	     wire->kind != BALLPICK_IVSHMEM_KIND_FINISH &&
	     wire->kind != BALLPICK_IVSHMEM_KIND_FINISH_ACK) ||
	    wire->flags != BALLPICK_IVSHMEM_FLAGS_NONE ||
	    wire->identity != identity_for(wire->source, wire->destination) ||
	    wire->payload_length != BALLPICK_IVSHMEM_PAYLOAD_BYTES ||
	    wire->checksum != fnv1a32(bytes, BALLPICK_IVSHMEM_CHECKSUM_BYTES)) {
		return -EPROTO;
	}

	fill_payload(expected_payload, wire->source, wire->destination,
		     wire->sequence, wire->kind);
	if (memcmp(wire->payload, expected_payload, sizeof(expected_payload)) !=
	    0) {
		return -EBADMSG;
	}
	return 0;
}

static uint64_t now_us(const struct ballpick_ivshmem_run_state *state)
{
	return state->runtime->now_us(state->runtime->context);
}

static bool canceled(const struct ballpick_ivshmem_run_state *state)
{
	return state->runtime->cancel_requested != NULL &&
	       state->runtime->cancel_requested(state->runtime->context) != 0;
}

static uint64_t elapsed_us(uint64_t start, uint64_t end)
{
	return end >= start ? end - start : 0U;
}

static uint64_t elapsed_ms(uint64_t start, uint64_t end)
{
	uint64_t elapsed = elapsed_us(start, end);

	return (elapsed + 999U) / 1000U;
}

static int32_t io_slice_ms(uint64_t now, uint64_t deadline)
{
	uint64_t remaining_us;
	uint64_t timeout_ms;

	if (now >= deadline) {
		return 0;
	}
	remaining_us = deadline - now;
	timeout_ms = (remaining_us + 999U) / 1000U;
	if (timeout_ms > BALLPICK_IVSHMEM_IO_SLICE_MS) {
		timeout_ms = BALLPICK_IVSHMEM_IO_SLICE_MS;
	}
	return (int32_t)timeout_ms;
}

static enum ballpick_ivshmem_io_result
send_frame(struct ballpick_ivshmem_run_state *state,
	   const uint8_t frame[BALLPICK_IVSHMEM_WIRE_BYTES])
{
	uint64_t deadline =
		now_us(state) + (uint64_t)state->timeout_ms * 1000U;

	for (;;) {
		uint64_t current;
		int32_t slice_ms;
		int result;

		if (canceled(state)) {
			return BALLPICK_IVSHMEM_IO_CANCELED;
		}
		current = now_us(state);
		slice_ms = io_slice_ms(current, deadline);
		result = ivshmem_send(state->connection, frame,
				  BALLPICK_IVSHMEM_WIRE_BYTES, slice_ms);
		if (result == 0) {
			return BALLPICK_IVSHMEM_IO_OK;
		}
		if (result != -EAGAIN && result != -EINTR) {
			state->error = result;
			return BALLPICK_IVSHMEM_IO_ERROR;
		}
		if (canceled(state)) {
			return BALLPICK_IVSHMEM_IO_CANCELED;
		}
		if (state->timeout_ms == 0 || now_us(state) >= deadline) {
			return BALLPICK_IVSHMEM_IO_TIMEOUT;
		}
	}
}

static enum ballpick_ivshmem_io_result
receive_frame(struct ballpick_ivshmem_run_state *state,
	      uint8_t frame[BALLPICK_IVSHMEM_WIRE_BYTES])
{
	uint64_t deadline =
		now_us(state) + (uint64_t)state->timeout_ms * 1000U;

	for (;;) {
		uint64_t current;
		int32_t slice_ms;
		int result;

		if (canceled(state)) {
			return BALLPICK_IVSHMEM_IO_CANCELED;
		}
		current = now_us(state);
		slice_ms = io_slice_ms(current, deadline);
		result = ivshmem_recv(state->connection, frame,
				  BALLPICK_IVSHMEM_WIRE_BYTES, slice_ms);
		if (result == (int)BALLPICK_IVSHMEM_WIRE_BYTES) {
			return BALLPICK_IVSHMEM_IO_OK;
		}
		if (result > 0) {
			state->error = -EMSGSIZE;
			return BALLPICK_IVSHMEM_IO_ERROR;
		}
		if (result != -EAGAIN && result != -EINTR) {
			state->error = result;
			return BALLPICK_IVSHMEM_IO_ERROR;
		}
		if (canceled(state)) {
			return BALLPICK_IVSHMEM_IO_CANCELED;
		}
		if (state->timeout_ms == 0 || now_us(state) >= deadline) {
			return BALLPICK_IVSHMEM_IO_TIMEOUT;
		}
	}
}

static enum ballpick_ivshmem_io_result
wait_for_peer_close(struct ballpick_ivshmem_run_state *state)
{
	uint8_t frame[BALLPICK_IVSHMEM_WIRE_BYTES];
	uint64_t deadline =
		now_us(state) + (uint64_t)state->timeout_ms * 1000U;

	for (;;) {
		int32_t slice_ms;
		int result;

		if (canceled(state)) {
			return BALLPICK_IVSHMEM_IO_CANCELED;
		}
		slice_ms = io_slice_ms(now_us(state), deadline);
		result = ivshmem_recv(state->connection, frame,
				  BALLPICK_IVSHMEM_WIRE_BYTES, slice_ms);
		if (result == -EPIPE) {
			return BALLPICK_IVSHMEM_IO_OK;
		}
		if (result > 0) {
			state->error = -EPROTO;
			return BALLPICK_IVSHMEM_IO_ERROR;
		}
		if (result != -EAGAIN && result != -EINTR) {
			state->error = result;
			return BALLPICK_IVSHMEM_IO_ERROR;
		}
		if (canceled(state)) {
			return BALLPICK_IVSHMEM_IO_CANCELED;
		}
		if (state->timeout_ms == 0 || now_us(state) >= deadline) {
			return BALLPICK_IVSHMEM_IO_TIMEOUT;
		}
	}
}

static int validate_frame(const struct ballpick_ivshmem_run_state *state,
			  const uint8_t bytes[BALLPICK_IVSHMEM_WIRE_BYTES],
			  uint8_t expected_kind, uint32_t expected_sequence)
{
	struct ballpick_ivshmem_wire wire;
	int result = decode_frame(bytes, &wire);

	if (result != 0) {
		return result;
	}
	if (wire.kind != expected_kind ||
	    wire.source != state->peer ||
	    wire.destination != state->local_peer ||
	    wire.sequence != expected_sequence) {
		return -EPROTO;
	}
	return 0;
}

static enum ballpick_ivshmem_result
result_from_io(enum ballpick_ivshmem_io_result io_result)
{
	switch (io_result) {
	case BALLPICK_IVSHMEM_IO_TIMEOUT:
		return BALLPICK_IVSHMEM_RESULT_TIMEOUT;
	case BALLPICK_IVSHMEM_IO_CANCELED:
		return BALLPICK_IVSHMEM_RESULT_CANCELED;
	case BALLPICK_IVSHMEM_IO_OK:
	case BALLPICK_IVSHMEM_IO_ERROR:
	default:
		return BALLPICK_IVSHMEM_RESULT_FAIL;
	}
}

static void report_waiting(struct ballpick_ivshmem_run_state *state)
{
	struct ballpick_ivshmem_report report = {
		.type = BALLPICK_IVSHMEM_REPORT_WAITING,
		.local_peer = state->local_peer,
		.peer = state->peer,
		.mode = state->mode,
		.timeout_ms = state->timeout_ms,
	};

	state->runtime->report(state->runtime->context, &report);
}

static void report_rtt(struct ballpick_ivshmem_run_state *state, uint32_t sequence,
		       uint64_t data_us, uint64_t reply_us, uint64_t rtt_us)
{
	struct ballpick_ivshmem_report report = {
		.type = BALLPICK_IVSHMEM_REPORT_RTT,
		.local_peer = state->local_peer,
		.peer = state->peer,
		.mode = state->mode,
		.timeout_ms = state->timeout_ms,
		.elapsed_ms = elapsed_ms(state->started_us, now_us(state)),
		.sequence = sequence,
		.data_us = data_us,
		.reply_us = reply_us,
		.rtt_us = rtt_us,
	};

	state->runtime->report(state->runtime->context, &report);
}

static void report_final(struct ballpick_ivshmem_run_state *state,
			 enum ballpick_ivshmem_result result, int error)
{
	struct ballpick_ivshmem_report report = {
		.local_peer = state->local_peer,
		.peer = state->peer,
		.mode = state->mode,
		.timeout_ms = state->timeout_ms,
		.elapsed_ms = elapsed_ms(state->started_us, now_us(state)),
		.count = BALLPICK_IVSHMEM_EXCHANGE_COUNT,
		.average_rtt_us =
			state->rtt_sum_us / BALLPICK_IVSHMEM_EXCHANGE_COUNT,
		.error = error,
	};

	if (result == BALLPICK_IVSHMEM_RESULT_PASS) {
		report.type = BALLPICK_IVSHMEM_REPORT_PASS;
	} else if (result == BALLPICK_IVSHMEM_RESULT_TIMEOUT) {
		report.type = BALLPICK_IVSHMEM_REPORT_TIMEOUT;
	} else if (result == BALLPICK_IVSHMEM_RESULT_CANCELED) {
		report.type = BALLPICK_IVSHMEM_REPORT_CANCELED;
	} else {
		report.type = BALLPICK_IVSHMEM_REPORT_FAIL;
	}
	state->runtime->report(state->runtime->context, &report);
}

static enum ballpick_ivshmem_result
run_sender(struct ballpick_ivshmem_run_state *state)
{
	uint8_t frame[BALLPICK_IVSHMEM_WIRE_BYTES];
	enum ballpick_ivshmem_io_result io_result;
	int result;

	for (uint32_t sequence = 0U; sequence < BALLPICK_IVSHMEM_EXCHANGE_COUNT;
	     sequence++) {
		uint64_t request_start_us;
		uint64_t request_sent_us;
		uint64_t reply_received_us;
		uint64_t data_us;
		uint64_t reply_us;
		uint64_t rtt_us;
		if (canceled(state)) {
			return BALLPICK_IVSHMEM_RESULT_CANCELED;
		}
		encode_frame(frame, BALLPICK_IVSHMEM_KIND_REQUEST,
			     state->local_peer, state->peer, sequence);
		request_start_us = now_us(state);
		io_result = send_frame(state, frame);
		request_sent_us = now_us(state);
		if (io_result != BALLPICK_IVSHMEM_IO_OK) {
			return result_from_io(io_result);
		}

		io_result = receive_frame(state, frame);
		reply_received_us = now_us(state);
		if (io_result != BALLPICK_IVSHMEM_IO_OK) {
			return result_from_io(io_result);
		}
		result = validate_frame(state, frame, BALLPICK_IVSHMEM_KIND_REPLY,
					sequence);
		if (result != 0) {
			state->error = result;
			return BALLPICK_IVSHMEM_RESULT_FAIL;
		}

		data_us = elapsed_us(request_start_us, request_sent_us);
		reply_us = elapsed_us(request_sent_us, reply_received_us);
		rtt_us = elapsed_us(request_start_us, reply_received_us);
		state->rtt_sum_us += rtt_us;
		report_rtt(state, sequence, data_us, reply_us, rtt_us);
	}

	encode_frame(frame, BALLPICK_IVSHMEM_KIND_FINISH, state->local_peer,
		     state->peer, BALLPICK_IVSHMEM_EXCHANGE_COUNT);
	result = send_frame(state, frame);
	if (result != BALLPICK_IVSHMEM_IO_OK) {
		return result_from_io(result);
	}
	result = receive_frame(state, frame);
	if (result != BALLPICK_IVSHMEM_IO_OK) {
		return result_from_io(result);
	}
	result = validate_frame(state, frame, BALLPICK_IVSHMEM_KIND_FINISH_ACK,
				BALLPICK_IVSHMEM_EXCHANGE_COUNT);
	if (result != 0) {
		state->error = result;
		return BALLPICK_IVSHMEM_RESULT_FAIL;
	}
	return BALLPICK_IVSHMEM_RESULT_PASS;
}

static enum ballpick_ivshmem_result
run_replier(struct ballpick_ivshmem_run_state *state)
{
	uint8_t frame[BALLPICK_IVSHMEM_WIRE_BYTES];
	enum ballpick_ivshmem_io_result io_result;
	int result;

	for (uint32_t sequence = 0U; sequence < BALLPICK_IVSHMEM_EXCHANGE_COUNT;
	     sequence++) {
		io_result = receive_frame(state, frame);
		if (io_result != BALLPICK_IVSHMEM_IO_OK) {
			return result_from_io(io_result);
		}
		result = validate_frame(state, frame, BALLPICK_IVSHMEM_KIND_REQUEST,
					sequence);
		if (result != 0) {
			state->error = result;
			return BALLPICK_IVSHMEM_RESULT_FAIL;
		}

		encode_frame(frame, BALLPICK_IVSHMEM_KIND_REPLY, state->local_peer,
			     state->peer, sequence);
		io_result = send_frame(state, frame);
		if (io_result != BALLPICK_IVSHMEM_IO_OK) {
			return result_from_io(io_result);
		}
	}

	io_result = receive_frame(state, frame);
	if (io_result != BALLPICK_IVSHMEM_IO_OK) {
		return result_from_io(io_result);
	}
	result = validate_frame(state, frame, BALLPICK_IVSHMEM_KIND_FINISH,
				BALLPICK_IVSHMEM_EXCHANGE_COUNT);
	if (result != 0) {
		state->error = result;
		return BALLPICK_IVSHMEM_RESULT_FAIL;
	}
	encode_frame(frame, BALLPICK_IVSHMEM_KIND_FINISH_ACK, state->local_peer,
		     state->peer, BALLPICK_IVSHMEM_EXCHANGE_COUNT);
	io_result = send_frame(state, frame);
	if (io_result != BALLPICK_IVSHMEM_IO_OK) {
		return result_from_io(io_result);
	}
	io_result = wait_for_peer_close(state);
	if (io_result != BALLPICK_IVSHMEM_IO_OK) {
		return result_from_io(io_result);
	}
	return BALLPICK_IVSHMEM_RESULT_PASS;
}

enum ballpick_ivshmem_result
ballpick_ivshmem_run(uint16_t local_peer, uint16_t peer,
		 enum ballpick_ivshmem_mode mode, int32_t timeout_ms,
		 const struct ballpick_ivshmem_runtime *runtime)
{
	struct ballpick_ivshmem_run_state state = {
		.local_peer = local_peer,
		.peer = peer,
		.mode = mode,
		.timeout_ms = timeout_ms,
		.runtime = runtime,
	};
	uint16_t peers[3];
	enum ballpick_ivshmem_result result = BALLPICK_IVSHMEM_RESULT_FAIL;
	bool opened = false;
	bool peer_found = false;
	int count;
	int close_result;

	if (runtime == NULL || runtime->now_us == NULL ||
	    runtime->report == NULL ||
	    (mode != BALLPICK_IVSHMEM_MODE_SEND &&
	     mode != BALLPICK_IVSHMEM_MODE_REPLY) ||
	    timeout_ms < 0 || timeout_ms > IVSHMEM_MAX_TIMEOUT_MS ||
	    local_peer > 2U || peer == local_peer) {
		return BALLPICK_IVSHMEM_RESULT_FAIL;
	}

	state.started_us = now_us(&state);
	count = ivshmem_list_peers(peers, sizeof(peers) / sizeof(peers[0]));
	if (count != (int)(sizeof(peers) / sizeof(peers[0])) - 1) {
		state.error = count < 0 ? count : -EINVAL;
		result = BALLPICK_IVSHMEM_RESULT_FAIL;
		goto report;
	}
	if (peers[0] == peers[1]) {
		state.error = -EINVAL;
		result = BALLPICK_IVSHMEM_RESULT_FAIL;
		goto report;
	}
	for (size_t index = 0U; index < (size_t)count; index++) {
		if (peers[index] == local_peer) {
			state.error = -EINVAL;
			result = BALLPICK_IVSHMEM_RESULT_FAIL;
			goto report;
		}
		if (peers[index] == peer) {
			peer_found = true;
		}
	}
	if (!peer_found) {
		state.error = -EINVAL;
		result = BALLPICK_IVSHMEM_RESULT_FAIL;
		goto report;
	}

	state.error = ivshmem_open_peer(peer, &state.connection);
	if (state.error != 0) {
		result = BALLPICK_IVSHMEM_RESULT_FAIL;
		goto report;
	}
	opened = true;
	report_waiting(&state);

	result = mode == BALLPICK_IVSHMEM_MODE_SEND ? run_sender(&state)
					       : run_replier(&state);

report:
	if (opened) {
		close_result = ivshmem_close(state.connection);
		state.connection = NULL;
		if (result == BALLPICK_IVSHMEM_RESULT_PASS && close_result != 0) {
			state.error = close_result;
			result = BALLPICK_IVSHMEM_RESULT_FAIL;
		}
	}
	report_final(&state, result, state.error);
	return result;
}

const char *ballpick_ivshmem_mode_name(enum ballpick_ivshmem_mode mode)
{
	return mode == BALLPICK_IVSHMEM_MODE_REPLY ? "reply" : "send";
}

int ballpick_ivshmem_parse_mode(const char *text, enum ballpick_ivshmem_mode *mode)
{
	if (text == NULL || mode == NULL) {
		return -EINVAL;
	}
	if (strcmp(text, "send") == 0) {
		*mode = BALLPICK_IVSHMEM_MODE_SEND;
		return 0;
	}
	if (strcmp(text, "reply") == 0) {
		*mode = BALLPICK_IVSHMEM_MODE_REPLY;
		return 0;
	}
	return -EINVAL;
}

static int parse_decimal(const char *text, uint32_t limit, uint32_t *value_out)
{
	uint32_t value = 0U;

	if (text == NULL || text[0] == '\0' || value_out == NULL) {
		return -EINVAL;
	}
	for (const char *cursor = text; *cursor != '\0'; cursor++) {
		uint32_t digit;

		if (*cursor < '0' || *cursor > '9') {
			return -EINVAL;
		}
		digit = (uint32_t)(*cursor - '0');
		if (value > (limit - digit) / 10U) {
			return -ERANGE;
		}
		value = value * 10U + digit;
	}
	*value_out = value;
	return 0;
}

int ballpick_ivshmem_parse_peer_id(const char *text, uint16_t *peer)
{
	uint32_t value;
	int result;

	if (peer == NULL) {
		return -EINVAL;
	}
	result = parse_decimal(text, UINT16_MAX, &value);
	if (result != 0) {
		return result;
	}
	*peer = (uint16_t)value;
	return 0;
}

int ballpick_ivshmem_parse_timeout_ms(const char *text, int32_t *timeout_ms)
{
	uint32_t value;
	int result;

	if (timeout_ms == NULL) {
		return -EINVAL;
	}
	result = parse_decimal(text, IVSHMEM_MAX_TIMEOUT_MS, &value);
	if (result != 0) {
		return result;
	}
	*timeout_ms = (int32_t)value;
	return 0;
}
