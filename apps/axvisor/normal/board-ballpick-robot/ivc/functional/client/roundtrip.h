/* SPDX-License-Identifier: Apache-2.0 */

#ifndef BALLPICK_IVC_ROUNDTRIP_H_
#define BALLPICK_IVC_ROUNDTRIP_H_

#include <stdint.h>

#include <ivc.h>

#define BALLPICK_IVC_DEFAULT_TIMEOUT_MS 30000
#define BALLPICK_IVC_EXCHANGE_COUNT 5U
#define BALLPICK_IVC_WIRE_BYTES IVC_MAX_RECORD_BYTES

enum ballpick_ivc_mode {
	BALLPICK_IVC_MODE_SEND = 0,
	BALLPICK_IVC_MODE_REPLY = 1,
};

enum ballpick_ivc_result {
	BALLPICK_IVC_RESULT_PASS = 0,
	BALLPICK_IVC_RESULT_FAIL = 1,
	BALLPICK_IVC_RESULT_TIMEOUT = 2,
	BALLPICK_IVC_RESULT_CANCELED = 3,
};

enum ballpick_ivc_report_type {
	BALLPICK_IVC_REPORT_WAITING = 0,
	BALLPICK_IVC_REPORT_RTT = 1,
	BALLPICK_IVC_REPORT_PASS = 2,
	BALLPICK_IVC_REPORT_TIMEOUT = 3,
	BALLPICK_IVC_REPORT_CANCELED = 4,
	BALLPICK_IVC_REPORT_FAIL = 5,
};

struct ballpick_ivc_report {
	enum ballpick_ivc_report_type type;
	uint16_t local_peer;
	uint16_t peer;
	enum ballpick_ivc_mode mode;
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

struct ballpick_ivc_runtime {
	void *context;
	uint64_t (*now_us)(void *context);
	int (*cancel_requested)(void *context);
	void (*report)(void *context, const struct ballpick_ivc_report *report);
};

/*
 * Run all five exchanges through the public IVC interface. The function owns
 * every handle it opens and closes it before returning for every outcome.
 */
enum ballpick_ivc_result
ballpick_ivc_run(uint16_t local_peer, uint16_t peer,
		 enum ballpick_ivc_mode mode, int32_t timeout_ms,
		 const struct ballpick_ivc_runtime *runtime);

const char *ballpick_ivc_mode_name(enum ballpick_ivc_mode mode);

int ballpick_ivc_parse_mode(const char *text, enum ballpick_ivc_mode *mode);
int ballpick_ivc_parse_peer_id(const char *text, uint16_t *peer);
int ballpick_ivc_parse_timeout_ms(const char *text, int32_t *timeout_ms);

#endif /* BALLPICK_IVC_ROUNDTRIP_H_ */
