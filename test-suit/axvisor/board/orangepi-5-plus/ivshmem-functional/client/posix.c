/* SPDX-License-Identifier: Apache-2.0 */

#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif

#include "roundtrip.h"

#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

#ifndef BALLPICK_LOCAL_PEER_ID
#error "BALLPICK_LOCAL_PEER_ID must be supplied by the build"
#endif

#if BALLPICK_LOCAL_PEER_ID != 0 && BALLPICK_LOCAL_PEER_ID != 1
#error "POSIX builds must use local peer 0 (Linux) or 1 (StarryOS)"
#endif

#define BALLPICK_LOCAL_PEER ((uint16_t)BALLPICK_LOCAL_PEER_ID)

static volatile sig_atomic_t cancel_requested;

static void handle_stop_signal(int signal_number)
{
	(void)signal_number;
	cancel_requested = 1;
}

static int install_signal_handlers(void)
{
	struct sigaction action;

	memset(&action, 0, sizeof(action));
	action.sa_handler = handle_stop_signal;
	if (sigemptyset(&action.sa_mask) != 0 ||
	    sigaction(SIGINT, &action, NULL) != 0 ||
	    sigaction(SIGTERM, &action, NULL) != 0) {
		return -errno;
	}
	return 0;
}

static uint64_t monotonic_now_us(void *context)
{
	struct timespec now;

	(void)context;
	if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
		return 0U;
	}
	return (uint64_t)now.tv_sec * 1000000U +
	       (uint64_t)now.tv_nsec / 1000U;
}

static int cancellation_requested(void *context)
{
	(void)context;
	return cancel_requested != 0;
}

static void print_report(void *context, const struct ballpick_ivshmem_report *report)
{
	const char *mode = ballpick_ivshmem_mode_name(report->mode);

	(void)context;
	switch (report->type) {
	case BALLPICK_IVSHMEM_REPORT_WAITING:
		printf("BALLPICK_IVSHMEM_WAITING local=%u peer=%u mode=%s "
		       "timeout_ms=%d\n",
		       (unsigned int)report->local_peer,
		       (unsigned int)report->peer, mode,
		       (int)report->timeout_ms);
		break;
	case BALLPICK_IVSHMEM_REPORT_RTT:
		printf("BALLPICK_IVSHMEM_RTT local=%u peer=%u mode=%s seq=%u "
		       "data_us=%llu reply_us=%llu rtt_us=%llu\n",
		       (unsigned int)report->local_peer,
		       (unsigned int)report->peer, mode,
		       (unsigned int)report->sequence,
		       (unsigned long long)report->data_us,
		       (unsigned long long)report->reply_us,
		       (unsigned long long)report->rtt_us);
		break;
	case BALLPICK_IVSHMEM_REPORT_PASS:
		if (report->mode == BALLPICK_IVSHMEM_MODE_SEND) {
			printf("BALLPICK_IVSHMEM_PASS local=%u peer=%u mode=%s "
			       "count=%u rtt_us=%llu\n",
			       (unsigned int)report->local_peer,
			       (unsigned int)report->peer, mode,
			       (unsigned int)report->count,
			       (unsigned long long)report->average_rtt_us);
		} else {
			printf("BALLPICK_IVSHMEM_PASS local=%u peer=%u mode=%s "
			       "count=%u\n",
			       (unsigned int)report->local_peer,
			       (unsigned int)report->peer, mode,
			       (unsigned int)report->count);
		}
		break;
	case BALLPICK_IVSHMEM_REPORT_TIMEOUT:
		printf("BALLPICK_IVSHMEM_TIMEOUT local=%u peer=%u mode=%s "
		       "timeout_ms=%d elapsed_ms=%llu\n",
		       (unsigned int)report->local_peer,
		       (unsigned int)report->peer, mode,
		       (int)report->timeout_ms,
		       (unsigned long long)report->elapsed_ms);
		break;
	case BALLPICK_IVSHMEM_REPORT_CANCELED:
		printf("BALLPICK_IVSHMEM_CANCELED local=%u peer=%u mode=%s "
		       "timeout_ms=%d elapsed_ms=%llu\n",
		       (unsigned int)report->local_peer,
		       (unsigned int)report->peer, mode,
		       (int)report->timeout_ms,
		       (unsigned long long)report->elapsed_ms);
		break;
	case BALLPICK_IVSHMEM_REPORT_FAIL:
		printf("BALLPICK_IVSHMEM_FAIL local=%u peer=%u mode=%s error=%d "
		       "elapsed_ms=%llu\n",
		       (unsigned int)report->local_peer,
		       (unsigned int)report->peer, mode, report->error,
		       (unsigned long long)report->elapsed_ms);
		break;
	}
	fflush(stdout);
}

static int usage(const char *program)
{
	fprintf(stderr,
		"usage: %s <send|reply> <peer-id> [timeout-ms]\n",
		program);
	return 2;
}

int main(int argc, char **argv)
{
	static const struct ballpick_ivshmem_runtime runtime = {
		.context = NULL,
		.now_us = monotonic_now_us,
		.cancel_requested = cancellation_requested,
		.report = print_report,
	};
	enum ballpick_ivshmem_mode mode;
	int32_t timeout_ms = BALLPICK_IVSHMEM_DEFAULT_TIMEOUT_MS;
	uint16_t peer;
	int result;

	setvbuf(stdout, NULL, _IOLBF, 0);
	if (argc != 3 && argc != 4) {
		return usage(argv[0]);
	}
	if (ballpick_ivshmem_parse_mode(argv[1], &mode) != 0 ||
	    ballpick_ivshmem_parse_peer_id(argv[2], &peer) != 0 ||
	    (argc == 4 &&
	     ballpick_ivshmem_parse_timeout_ms(argv[3], &timeout_ms) != 0)) {
		return usage(argv[0]);
	}
	result = install_signal_handlers();
	if (result != 0) {
		struct ballpick_ivshmem_report report = {
			.type = BALLPICK_IVSHMEM_REPORT_FAIL,
			.local_peer = BALLPICK_LOCAL_PEER,
			.peer = peer,
			.mode = mode,
			.timeout_ms = timeout_ms,
			.error = result,
		};

		print_report(NULL, &report);
		return 1;
	}

	result = ballpick_ivshmem_run(BALLPICK_LOCAL_PEER, peer, mode, timeout_ms,
				  &runtime);
	return result == BALLPICK_IVSHMEM_RESULT_PASS ? 0 : 1;
}
