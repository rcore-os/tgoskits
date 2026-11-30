/* SPDX-License-Identifier: Apache-2.0 */

#include "roundtrip.h"

#include <errno.h>
#include <stdbool.h>
#include <stdint.h>

#include <zephyr/kernel.h>
#include <zephyr/shell/shell.h>

#ifndef BALLPICK_LOCAL_PEER_ID
#error "BALLPICK_LOCAL_PEER_ID must be supplied by CMake"
#endif

#if BALLPICK_LOCAL_PEER_ID != 2
#error "Zephyr BallPick must use local peer 2"
#endif

#define BALLPICK_LOCAL_PEER ((uint16_t)BALLPICK_LOCAL_PEER_ID)
#define BALLPICK_WORKER_STACK_SIZE 8192U

struct ballpick_command {
	enum ballpick_ivshmem_mode mode;
	uint16_t peer;
	int32_t timeout_ms;
	enum ballpick_ivshmem_result result;
};

K_THREAD_STACK_DEFINE(ballpick_worker_stack, BALLPICK_WORKER_STACK_SIZE);
static struct k_thread ballpick_worker_thread;
static K_SEM_DEFINE(ballpick_worker_done, 0, 1);
static atomic_t ballpick_command_active;
static atomic_t ballpick_cancel_requested;
static struct ballpick_command command;

static void print_report(void *context, const struct ballpick_ivshmem_report *report)
{
	const struct shell *shell = context;
	const char *mode = ballpick_ivshmem_mode_name(report->mode);

	switch (report->type) {
	case BALLPICK_IVSHMEM_REPORT_WAITING:
		shell_print(shell,
			    "BALLPICK_IVSHMEM_WAITING local=%u peer=%u mode=%s "
			    "timeout_ms=%d",
			    (unsigned int)report->local_peer,
			    (unsigned int)report->peer, mode,
			    (int)report->timeout_ms);
		break;
	case BALLPICK_IVSHMEM_REPORT_RTT:
		shell_print(shell,
			    "BALLPICK_IVSHMEM_RTT local=%u peer=%u mode=%s seq=%u "
			    "data_us=%llu reply_us=%llu rtt_us=%llu",
			    (unsigned int)report->local_peer,
			    (unsigned int)report->peer, mode,
			    (unsigned int)report->sequence,
			    (unsigned long long)report->data_us,
			    (unsigned long long)report->reply_us,
			    (unsigned long long)report->rtt_us);
		break;
	case BALLPICK_IVSHMEM_REPORT_PASS:
		if (report->mode == BALLPICK_IVSHMEM_MODE_SEND) {
			shell_print(shell,
				    "BALLPICK_IVSHMEM_PASS local=%u peer=%u mode=%s "
				    "count=%u rtt_us=%llu",
				    (unsigned int)report->local_peer,
				    (unsigned int)report->peer, mode,
				    (unsigned int)report->count,
				    (unsigned long long)report->average_rtt_us);
		} else {
			shell_print(shell,
				    "BALLPICK_IVSHMEM_PASS local=%u peer=%u mode=%s "
				    "count=%u",
				    (unsigned int)report->local_peer,
				    (unsigned int)report->peer, mode,
				    (unsigned int)report->count);
		}
		break;
	case BALLPICK_IVSHMEM_REPORT_TIMEOUT:
		shell_print(shell,
			    "BALLPICK_IVSHMEM_TIMEOUT local=%u peer=%u mode=%s "
			    "timeout_ms=%d elapsed_ms=%llu",
			    (unsigned int)report->local_peer,
			    (unsigned int)report->peer, mode,
			    (int)report->timeout_ms,
			    (unsigned long long)report->elapsed_ms);
		break;
	case BALLPICK_IVSHMEM_REPORT_CANCELED:
		shell_print(shell,
			    "BALLPICK_IVSHMEM_CANCELED local=%u peer=%u mode=%s "
			    "timeout_ms=%d elapsed_ms=%llu",
			    (unsigned int)report->local_peer,
			    (unsigned int)report->peer, mode,
			    (int)report->timeout_ms,
			    (unsigned long long)report->elapsed_ms);
		break;
	case BALLPICK_IVSHMEM_REPORT_FAIL:
		shell_print(shell,
			    "BALLPICK_IVSHMEM_FAIL local=%u peer=%u mode=%s "
			    "error=%d elapsed_ms=%llu",
			    (unsigned int)report->local_peer,
			    (unsigned int)report->peer, mode, report->error,
			    (unsigned long long)report->elapsed_ms);
		break;
	}
}

static uint64_t monotonic_now_us(void *context)
{
	(void)context;
	return k_cyc_to_us_floor64(k_cycle_get_64());
}

static int cancellation_requested(void *context)
{
	(void)context;
	return atomic_get(&ballpick_cancel_requested) != 0;
}

static void worker_entry(void *first, void *second, void *third)
{
	const struct ballpick_ivshmem_runtime runtime = {
		.context = first,
		.now_us = monotonic_now_us,
		.cancel_requested = cancellation_requested,
		.report = print_report,
	};

	(void)second;
	(void)third;
	command.result = ballpick_ivshmem_run(BALLPICK_LOCAL_PEER, command.peer,
					  command.mode, command.timeout_ms,
					  &runtime);
	k_sem_give(&ballpick_worker_done);
}

static int parse_arguments(size_t argc, char **argv,
			   enum ballpick_ivshmem_mode mode)
{
	int32_t timeout_ms = BALLPICK_IVSHMEM_DEFAULT_TIMEOUT_MS;

	if ((argc != 2U && argc != 3U) ||
	    ballpick_ivshmem_parse_peer_id(argv[1], &command.peer) != 0 ||
	    (argc == 3U &&
	     ballpick_ivshmem_parse_timeout_ms(argv[2], &timeout_ms) != 0)) {
		return -EINVAL;
	}
	command.mode = mode;
	command.timeout_ms = timeout_ms;
	return 0;
}

static int run_command(const struct shell *shell, size_t argc, char **argv,
		       enum ballpick_ivshmem_mode mode)
{
	struct ballpick_ivshmem_report report = {
		.type = BALLPICK_IVSHMEM_REPORT_FAIL,
		.local_peer = BALLPICK_LOCAL_PEER,
		.peer = 0U,
		.mode = mode,
		.timeout_ms = BALLPICK_IVSHMEM_DEFAULT_TIMEOUT_MS,
	};
	uint8_t ignored_input[1];
	bool canceled_by_shell = false;
	int result;

	if (parse_arguments(argc, argv, mode) != 0) {
		shell_error(shell,
			    "usage: ivshmem <send|reply> <peer-id> [timeout-ms]");
		report.error = -EINVAL;
		print_report((void *)shell, &report);
		return -EINVAL;
	}
	report.peer = command.peer;
	report.timeout_ms = command.timeout_ms;

	if (!atomic_cas(&ballpick_command_active, 0, 1)) {
		report.error = -EBUSY;
		print_report((void *)shell, &report);
		return -EBUSY;
	}

	atomic_clear(&ballpick_cancel_requested);
	k_sem_init(&ballpick_worker_done, 0, 1);
	k_thread_create(&ballpick_worker_thread, ballpick_worker_stack,
			K_THREAD_STACK_SIZEOF(ballpick_worker_stack),
			worker_entry, (void *)shell, NULL, NULL,
			K_PRIO_PREEMPT(5), 0, K_NO_WAIT);
	k_thread_name_set(&ballpick_worker_thread, "ballpick_ivshmem");

	while (k_sem_take(&ballpick_worker_done, K_MSEC(10)) != 0) {
		result = shell_readline(shell, ignored_input,
					sizeof(ignored_input), K_MSEC(10));
		if (result == -ECANCELED) {
			atomic_set(&ballpick_cancel_requested, 1);
			canceled_by_shell = true;
			break;
		}
	}
	if (canceled_by_shell) {
		k_sem_take(&ballpick_worker_done, K_FOREVER);
	}
	result = k_thread_join(&ballpick_worker_thread, K_FOREVER);
	atomic_clear(&ballpick_command_active);
	if (result != 0) {
		report.error = result;
		print_report((void *)shell, &report);
		return result;
	}
	return command.result == BALLPICK_IVSHMEM_RESULT_PASS ? 0 : 1;
}

static int cmd_send(const struct shell *shell, size_t argc, char **argv)
{
	return run_command(shell, argc, argv, BALLPICK_IVSHMEM_MODE_SEND);
}

static int cmd_reply(const struct shell *shell, size_t argc, char **argv)
{
	return run_command(shell, argc, argv, BALLPICK_IVSHMEM_MODE_REPLY);
}

SHELL_STATIC_SUBCMD_SET_CREATE(
	ballpick_subcommands,
	SHELL_CMD_ARG(send, NULL,
		      "Send five requests to <peer-id>; optional timeout in ms.",
		      cmd_send, 2, 1),
	SHELL_CMD_ARG(reply, NULL,
		      "Reply to five requests from <peer-id>; optional timeout in ms.",
		      cmd_reply, 2, 1),
	SHELL_SUBCMD_SET_END);

SHELL_CMD_ARG_REGISTER(ivshmem, &ballpick_subcommands,
		       "BallPick ivshmem request/reply round trip.", NULL, 1, 0);

int main(void)
{
	printk("BallPick ivshmem round-trip shell ready.\n");
	return 0;
}
