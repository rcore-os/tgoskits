/* SPDX-License-Identifier: Apache-2.0 */

#ifndef BALLPICK_IVSHMEM_ROUNDTRIP_H_
#define BALLPICK_IVSHMEM_ROUNDTRIP_H_

#include <stdint.h>

#include <ivshmem.h>

#define BALLPICK_IVSHMEM_DEFAULT_TIMEOUT_MS 30000
#define BALLPICK_IVSHMEM_EXCHANGE_COUNT 5U
#define BALLPICK_IVSHMEM_WIRE_BYTES IVSHMEM_MAX_RECORD_BYTES

enum ballpick_ivshmem_mode {
	BALLPICK_IVSHMEM_MODE_SEND = 0,
	BALLPICK_IVSHMEM_MODE_REPLY = 1,
};

enum ballpick_ivshmem_result {
	BALLPICK_IVSHMEM_RESULT_PASS = 0,
	BALLPICK_IVSHMEM_RESULT_FAIL = 1,
	BALLPICK_IVSHMEM_RESULT_TIMEOUT = 2,
	BALLPICK_IVSHMEM_RESULT_CANCELED = 3,
};

enum ballpick_ivshmem_report_type {
	BALLPICK_IVSHMEM_REPORT_WAITING = 0,
	BALLPICK_IVSHMEM_REPORT_RTT = 1,
	BALLPICK_IVSHMEM_REPORT_PASS = 2,
	BALLPICK_IVSHMEM_REPORT_TIMEOUT = 3,
	BALLPICK_IVSHMEM_REPORT_CANCELED = 4,
	BALLPICK_IVSHMEM_REPORT_FAIL = 5,
};

struct ballpick_ivshmem_report {
	enum ballpick_ivshmem_report_type type;
	uint16_t local_peer;
	uint16_t peer;
	enum ballpick_ivshmem_mode mode;
	int32_t timeout_ms;
	uint64_t elapsed_ms;
	uint32_t sequence;
	uint32_t count;
	uint64_t data_us;
	uint64_t reply_us;
	uint64_t rtt_us;
	uint64_t average_rtt_us;
	int error;
};

struct ballpick_ivshmem_runtime {
	void *context;
	uint64_t (*now_us)(void *context);
	int (*cancel_requested)(void *context);
	void (*report)(void *context, const struct ballpick_ivshmem_report *report);
};

/*
 * Run all five exchanges through the public IVSHMEM interface. The function owns
 * every handle it opens and closes it before returning for every outcome.
 */
enum ballpick_ivshmem_result
ballpick_ivshmem_run(uint16_t local_peer, uint16_t peer,
		 enum ballpick_ivshmem_mode mode, int32_t timeout_ms,
		 const struct ballpick_ivshmem_runtime *runtime);

const char *ballpick_ivshmem_mode_name(enum ballpick_ivshmem_mode mode);

int ballpick_ivshmem_parse_mode(const char *text, enum ballpick_ivshmem_mode *mode);
int ballpick_ivshmem_parse_peer_id(const char *text, uint16_t *peer);
int ballpick_ivshmem_parse_timeout_ms(const char *text, int32_t *timeout_ms);

#endif /* BALLPICK_IVSHMEM_ROUNDTRIP_H_ */
