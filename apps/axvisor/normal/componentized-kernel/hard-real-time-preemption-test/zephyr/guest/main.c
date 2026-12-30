#include <errno.h>
#include <stdbool.h>
#include <stdint.h>

#include <zephyr/kernel.h>
#include <zephyr/kernel/internal/mm.h>
#include <zephyr/shell/shell.h>
#include <zephyr/shell/shell_uart.h>
#include <zephyr/sys/atomic.h>
#include <zephyr/sys/printk.h>
#include <zephyr/sys/sys_io.h>

#include "irq_latency.h"

#define GPIO3_BASE 0xfec40000UL
#define BUS_IOC_BASE 0xfd5f8000UL
#define GPIO3_A_IOMUX_L 0x60U
#define GPIO_SWPORT_DR_L 0x00U
#define GPIO_SWPORT_DDR_L 0x08U
#define GPIO_EXT_PORT 0x70U
#define GPIO3_A0_BIT 1U
#define GPIO3_A0_WRITE_MASK (GPIO3_A0_BIT << 16)

#define HIGH_PRIORITY 0
#define LOW_PRIORITY 5
#define TEST_ROUNDS 3U
#define SAMPLES_PER_ROUND 10000U
#define TRIGGER_PERIOD_US 1000U
#define WORKLOAD_ITERATIONS 4096U

#define MEASURE_PREEMPTION (1U << 0)
#define MEASURE_JITTER (1U << 1)
#define MEASURE_BOTH (MEASURE_PREEMPTION | MEASURE_JITTER)
#define MEASURE_IRQ (1U << 2)

K_THREAD_STACK_DEFINE(low_stack, 4096);
K_THREAD_STACK_DEFINE(high_stack, 4096);
K_THREAD_STACK_DEFINE(benchmark_stack, 4096);
K_SEM_DEFINE(high_release, 0, 1);
K_SEM_DEFINE(test_done, 0, 1);

static struct k_thread low_thread;
static struct k_thread high_thread;
static struct k_timer trigger_timer;
static uintptr_t gpio3;
static uint64_t counter_hz;
static uint64_t expected_workload_result;
static volatile uint64_t release_tick;
static volatile uint64_t low_workload;
static atomic_t running;
static atomic_t pending;
static atomic_t stop_requested;
static uint32_t sample_count;
static uint32_t trigger_count;
static uint32_t skipped_triggers;
static uint32_t work_error_count;
static uint64_t sum_ticks;
static uint64_t min_ticks;
static uint64_t max_ticks;
static uint64_t response_min_ticks;
static uint64_t response_max_ticks;

static inline uint64_t read_cntvct(void)
{
	uint64_t value;
	__asm__ volatile("isb; mrs %0, cntvct_el0" : "=r"(value) : : "memory");
	return value;
}

static inline uint64_t read_cntfrq(void)
{
	uint64_t value;
	__asm__ volatile("isb; mrs %0, cntfrq_el0" : "=r"(value) : : "memory");
	return value;
}

static uint64_t ticks_to_us_x100(uint64_t ticks)
{
	return counter_hz == 0 ? 0 : ticks * 100000000ULL / counter_hz;
}

static uint32_t run_fixed_workload(void)
{
	uint32_t acc = 0x12345678U;

	for (uint32_t i = 0; i < WORKLOAD_ITERATIONS; i++) {
		acc = acc * 1664525U + 1013904223U;
		acc ^= i;
		__asm__ volatile("" : "+r"(acc) : : "cc");
	}
	return acc;
}

static void gpio_set(bool high)
{
	sys_write32(GPIO3_A0_WRITE_MASK | (high ? GPIO3_A0_BIT : 0),
		    gpio3 + GPIO_SWPORT_DR_L);
}

static bool gpio_is_high(void)
{
	return (sys_read32(gpio3 + GPIO_EXT_PORT) & GPIO3_A0_BIT) != 0;
}

static bool gpio_setup(void)
{
	uint8_t *gpio = NULL;
	uint8_t *ioc = NULL;

	k_mem_map_phys_bare(&gpio, GPIO3_BASE, 4096,
			    K_MEM_CACHE_NONE | K_MEM_PERM_RW);
	k_mem_map_phys_bare(&ioc, BUS_IOC_BASE, 4096,
			    K_MEM_CACHE_NONE | K_MEM_PERM_RW);
	if (!gpio || !ioc) {
		if (gpio) {
			k_mem_unmap_phys_bare(gpio, 4096);
		}
		if (ioc) {
			k_mem_unmap_phys_bare(ioc, 4096);
		}
		return false;
	}

	gpio3 = (uintptr_t)gpio;
	uintptr_t iomux = (uintptr_t)ioc + GPIO3_A_IOMUX_L;
	sys_write32(0xfU << 16, iomux);
	gpio_set(false);
	sys_write32(GPIO3_A0_WRITE_MASK | GPIO3_A0_BIT,
		    gpio3 + GPIO_SWPORT_DDR_L);

	bool configured = (sys_read32(iomux) & 0xfU) == 0 &&
			  (sys_read32(gpio3 + GPIO_SWPORT_DDR_L) & GPIO3_A0_BIT) != 0;
	k_mem_unmap_phys_bare(ioc, 4096);
	if (!configured) {
		k_mem_unmap_phys_bare(gpio, 4096);
		gpio3 = 0;
	}
	return configured;
}

static bool gpio_check_output(void)
{
	gpio_set(true);
	k_busy_wait(1);
	bool high = gpio_is_high();
	gpio_set(false);
	k_busy_wait(1);
	bool low = !gpio_is_high();

	return high && low;
}

static void gpio_cleanup(void)
{
	if (gpio3 != 0) {
		gpio_set(false);
		k_mem_unmap_phys_bare((uint8_t *)gpio3, 4096);
		gpio3 = 0;
	}
}

static void trigger_expiry(struct k_timer *timer)
{
	ARG_UNUSED(timer);
	if (!atomic_get(&running)) {
		return;
	}
	trigger_count++;
	if (atomic_get(&pending)) {
		skipped_triggers++;
		return;
	}

	if (atomic_cas(&pending, 0, 1)) {
		/* Rising edge is the release boundary for the high-priority task. */
		release_tick = read_cntvct();
		if (gpio3 != 0) {
			gpio_set(true);
		}
		k_sem_give(&high_release);
	}
}

static void high_task(void *arg1, void *arg2, void *arg3)
{
	ARG_UNUSED(arg1);
	ARG_UNUSED(arg2);
	ARG_UNUSED(arg3);

	while (true) {
		k_sem_take(&high_release, K_FOREVER);
		uint64_t begin = release_tick;
		uint64_t entry = read_cntvct();
		uint64_t latency = entry - begin;

		/* Falling edge is the first high-priority task measurement point. */
		if (gpio3 != 0) {
			gpio_set(false);
		}

		uint32_t work_result = run_fixed_workload();
		uint64_t complete = read_cntvct();
		uint64_t response = complete - begin;

		if (work_result != expected_workload_result) {
			work_error_count++;
		}

		if (sample_count == 0 || latency < min_ticks) {
			min_ticks = latency;
		}
		if (latency > max_ticks) {
			max_ticks = latency;
		}
		sum_ticks += latency;

		if (sample_count == 0 || response < response_min_ticks) {
			response_min_ticks = response;
		}
		if (response > response_max_ticks) {
			response_max_ticks = response;
		}
		sample_count++;
		atomic_set(&pending, 0);

		if (sample_count >= SAMPLES_PER_ROUND) {
			atomic_set(&running, 0);
			atomic_set(&stop_requested, 1);
			k_timer_stop(&trigger_timer);
			k_sem_give(&test_done);
		}
	}
}

static void low_task(void *arg1, void *arg2, void *arg3)
{
	ARG_UNUSED(arg1);
	ARG_UNUSED(arg2);
	ARG_UNUSED(arg3);

	while (!atomic_get(&stop_requested)) {
		low_workload = low_workload * 1664525U + 1013904223U;
		__asm__ volatile("" : : "r"(low_workload) : "memory");
	}
}

static int run_measurement(uint32_t mode)
{
	bool use_gpio = (mode & (MEASURE_PREEMPTION | MEASURE_JITTER)) != 0;
	bool use_irq = (mode & MEASURE_IRQ) != 0;

	if (use_gpio) {
		if (!gpio_setup()) {
			printk("ERROR reason=gpio3-a0-setup\n");
			return -EIO;
		}
		if (!gpio_check_output()) {
			gpio_cleanup();
			printk("ERROR reason=gpio3-a0-readback\n");
			return -EIO;
		}
	}
	counter_hz = read_cntfrq();
	if (counter_hz == 0) {
		gpio_cleanup();
		printk("ERROR reason=invalid-counter-frequency\n");
		return -EIO;
	}

	expected_workload_result = run_fixed_workload();
	k_sem_reset(&high_release);
	k_sem_reset(&test_done);
	if (use_irq) {
		irq_latency_install();
	}

	uint64_t total_sum_ticks = 0;
	uint64_t total_min_ticks = UINT64_MAX;
	uint64_t total_max_ticks = 0;
	uint32_t total_samples = 0;
	uint32_t total_triggers = 0;
	uint32_t total_skipped = 0;
	uint64_t total_response_min_ticks = UINT64_MAX;
	uint64_t total_response_max_ticks = 0;
	uint32_t total_work_errors = 0;
	uint64_t total_irq_sum_ticks = 0;
	uint64_t total_irq_min_ticks = UINT64_MAX;
	uint64_t total_irq_max_ticks = 0;
	uint32_t total_irq_samples = 0;
	uint32_t total_irq_skipped = 0;

	for (uint32_t round = 1; round <= TEST_ROUNDS; ++round) {
		k_sem_reset(&high_release);
		k_sem_reset(&test_done);
		atomic_set(&running, 1);
		atomic_set(&pending, 0);
		atomic_set(&stop_requested, 0);
		sample_count = 0;
		trigger_count = 0;
		skipped_triggers = 0;
		work_error_count = 0;
		sum_ticks = 0;
		min_ticks = UINT64_MAX;
		max_ticks = 0;
		response_min_ticks = UINT64_MAX;
		response_max_ticks = 0;

		k_tid_t high = k_thread_create(&high_thread, high_stack,
					       K_THREAD_STACK_SIZEOF(high_stack), high_task,
					       NULL, NULL, NULL, HIGH_PRIORITY, 0, K_NO_WAIT);
		k_tid_t low = k_thread_create(&low_thread, low_stack,
					      K_THREAD_STACK_SIZEOF(low_stack), low_task,
					      NULL, NULL, NULL, LOW_PRIORITY, 0, K_NO_WAIT);

		if (use_irq) {
			irq_latency_begin_round();
		}
		k_timer_init(&trigger_timer, trigger_expiry, NULL);
		k_timer_start(&trigger_timer, K_USEC(TRIGGER_PERIOD_US),
			      K_USEC(TRIGGER_PERIOD_US));
		k_sem_take(&test_done, K_FOREVER);
		k_thread_abort(low);
		k_thread_abort(high);
		k_thread_join(low, K_FOREVER);
		k_thread_join(high, K_FOREVER);
		k_timer_stop(&trigger_timer);

		struct irq_latency_stats irq_stats = {0};
		if (use_irq) {
			irq_latency_end_round();
			irq_latency_get_stats(&irq_stats);
		}

		uint32_t samples = sample_count;
		uint64_t latency_min_us = samples == 0 ? 0 : ticks_to_us_x100(min_ticks);
		uint64_t latency_max_us = samples == 0 ? 0 : ticks_to_us_x100(max_ticks);
		uint64_t latency_avg_us = samples == 0 ? 0 :
					  ticks_to_us_x100(sum_ticks / samples);
		uint64_t round_response_min_ticks = samples == 0 ? 0 : response_min_ticks;
		uint64_t round_response_max_ticks = samples == 0 ? 0 : response_max_ticks;
		uint64_t response_min_us = ticks_to_us_x100(round_response_min_ticks);
		uint64_t response_max_us = ticks_to_us_x100(round_response_max_ticks);
		uint64_t jitter_ticks = round_response_max_ticks - round_response_min_ticks;
		uint64_t jitter_us = ticks_to_us_x100(jitter_ticks);
		uint64_t irq_min_us = irq_stats.samples == 0 ? 0 :
				      ticks_to_us_x100(irq_stats.min_ticks);
		uint64_t irq_max_us = irq_stats.samples == 0 ? 0 :
				      ticks_to_us_x100(irq_stats.max_ticks);
		uint64_t irq_avg_us = irq_stats.samples == 0 ? 0 :
				      ticks_to_us_x100(irq_stats.sum_ticks / irq_stats.samples);

		if (mode & MEASURE_PREEMPTION) {
			printk("ROUND %u/%u preemption samples=%u min_us=%llu.%02llu "
			       "avg_us=%llu.%02llu max_us=%llu.%02llu skipped=%u\n",
			       round, TEST_ROUNDS, samples,
			       (unsigned long long)(latency_min_us / 100U),
			       (unsigned long long)(latency_min_us % 100U),
			       (unsigned long long)(latency_avg_us / 100U),
			       (unsigned long long)(latency_avg_us % 100U),
			       (unsigned long long)(latency_max_us / 100U),
			       (unsigned long long)(latency_max_us % 100U),
			       skipped_triggers);
		}
		if (mode & MEASURE_JITTER) {
			printk("ROUND %u/%u response_jitter samples=%u "
			       "response_min_us=%llu.%02llu response_max_us=%llu.%02llu "
			       "jitter_us=%llu.%02llu skipped=%u work_errors=%u\n",
			       round, TEST_ROUNDS, samples,
			       (unsigned long long)(response_min_us / 100U),
			       (unsigned long long)(response_min_us % 100U),
			       (unsigned long long)(response_max_us / 100U),
			       (unsigned long long)(response_max_us % 100U),
			       (unsigned long long)(jitter_us / 100U),
			       (unsigned long long)(jitter_us % 100U),
			       skipped_triggers, work_error_count);
		}
		if (mode & MEASURE_IRQ) {
			printk("ROUND %u/%u irq_latency samples=%u min_us=%llu.%02llu "
			       "avg_us=%llu.%02llu max_us=%llu.%02llu skipped=%u\n",
			       round, TEST_ROUNDS, irq_stats.samples,
			       (unsigned long long)(irq_min_us / 100U),
			       (unsigned long long)(irq_min_us % 100U),
			       (unsigned long long)(irq_avg_us / 100U),
			       (unsigned long long)(irq_avg_us % 100U),
			       (unsigned long long)(irq_max_us / 100U),
			       (unsigned long long)(irq_max_us % 100U),
			       irq_stats.skipped);
		}

		total_samples += samples;
		total_sum_ticks += sum_ticks;
		if (samples > 0) {
			total_min_ticks = MIN(total_min_ticks, min_ticks);
			total_max_ticks = MAX(total_max_ticks, max_ticks);
			total_response_min_ticks = MIN(total_response_min_ticks,
						       round_response_min_ticks);
			total_response_max_ticks = MAX(total_response_max_ticks,
						       round_response_max_ticks);
		}
		total_triggers += trigger_count;
		total_skipped += skipped_triggers;
		total_work_errors += work_error_count;
		if (use_irq) {
			total_irq_sum_ticks += irq_stats.sum_ticks;
			total_irq_samples += irq_stats.samples;
			total_irq_skipped += irq_stats.skipped;
			if (irq_stats.samples > 0) {
				total_irq_min_ticks = MIN(total_irq_min_ticks, irq_stats.min_ticks);
				total_irq_max_ticks = MAX(total_irq_max_ticks, irq_stats.max_ticks);
			}
		}
	}

	if (use_irq) {
		irq_latency_uninstall();
	}

	uint64_t latency_min_us = total_samples == 0 ? 0 :
				  ticks_to_us_x100(total_min_ticks);
	uint64_t latency_max_us = total_samples == 0 ? 0 :
				  ticks_to_us_x100(total_max_ticks);
	uint64_t latency_avg_us = total_samples == 0 ? 0 :
				  ticks_to_us_x100(total_sum_ticks / total_samples);
	uint64_t response_min_ticks = total_samples == 0 ? 0 : total_response_min_ticks;
	uint64_t response_max_ticks = total_samples == 0 ? 0 : total_response_max_ticks;
	uint64_t response_min_us = ticks_to_us_x100(response_min_ticks);
	uint64_t response_max_us = ticks_to_us_x100(response_max_ticks);
	uint64_t jitter_ticks = response_max_ticks - response_min_ticks;
	uint64_t jitter_us = ticks_to_us_x100(jitter_ticks);
	uint64_t irq_min_us = total_irq_samples == 0 ? 0 :
			      ticks_to_us_x100(total_irq_min_ticks);
	uint64_t irq_max_us = total_irq_samples == 0 ? 0 :
			      ticks_to_us_x100(total_irq_max_ticks);
	uint64_t irq_avg_us = total_irq_samples == 0 ? 0 :
			      ticks_to_us_x100(total_irq_sum_ticks / total_irq_samples);

	if (mode & MEASURE_PREEMPTION) {
		printk("SUMMARY preemption samples=%u min_us=%llu.%02llu "
		       "avg_us=%llu.%02llu max_us=%llu.%02llu "
		       "triggers=%u handled=%u skipped=%u\n",
		       total_samples,
		       (unsigned long long)(latency_min_us / 100U),
		       (unsigned long long)(latency_min_us % 100U),
		       (unsigned long long)(latency_avg_us / 100U),
		       (unsigned long long)(latency_avg_us % 100U),
		       (unsigned long long)(latency_max_us / 100U),
		       (unsigned long long)(latency_max_us % 100U),
		       total_triggers, total_samples, total_skipped);
	}
	if (mode & MEASURE_JITTER) {
		printk("SUMMARY response_jitter samples=%u "
		       "response_min_us=%llu.%02llu response_max_us=%llu.%02llu "
		       "jitter_us=%llu.%02llu "
		       "triggers=%u handled=%u skipped=%u work_errors=%u\n",
		       total_samples,
		       (unsigned long long)(response_min_us / 100U),
		       (unsigned long long)(response_min_us % 100U),
		       (unsigned long long)(response_max_us / 100U),
		       (unsigned long long)(response_max_us % 100U),
		       (unsigned long long)(jitter_us / 100U),
		       (unsigned long long)(jitter_us % 100U),
		       total_triggers, total_samples, total_skipped,
		       total_work_errors);
	}
	if (mode & MEASURE_IRQ) {
		printk("SUMMARY irq_latency samples=%u min_us=%llu.%02llu "
		       "avg_us=%llu.%02llu max_us=%llu.%02llu "
		       "triggers=%u handled=%u skipped=%u\n",
		       total_irq_samples,
		       (unsigned long long)(irq_min_us / 100U),
		       (unsigned long long)(irq_min_us % 100U),
		       (unsigned long long)(irq_avg_us / 100U),
		       (unsigned long long)(irq_avg_us % 100U),
		       (unsigned long long)(irq_max_us / 100U),
		       (unsigned long long)(irq_max_us % 100U),
		       total_triggers, total_irq_samples, total_irq_skipped);
	}

	gpio_cleanup();
	return 0;
}

static void benchmark_thread(void *arg1, void *arg2, void *arg3)
{
	int *result = arg2;
	ARG_UNUSED(arg3);
	uint32_t mode = (uint32_t)(uintptr_t)arg1;

	*result = run_measurement(mode);
}

static int run_measurement_command(const struct shell *shell, uint32_t mode)
{
	if (shell != shell_backend_uart_get_ptr()) {
		return -ENOTSUP;
	}
	struct shell_uart_polling *uart = shell->iface->ctx;

	k_timer_stop(&uart->rx_timer);
	static struct k_thread benchmark;
	int result = -EIO;
	k_tid_t task = k_thread_create(&benchmark, benchmark_stack,
				       K_THREAD_STACK_SIZEOF(benchmark_stack),
				       benchmark_thread, (void *)(uintptr_t)mode,
				       &result, NULL, -2, 0, K_NO_WAIT);
	int err = k_thread_join(task, K_FOREVER);
	if (err != 0) {
		k_thread_abort(task);
	}
	const k_timeout_t poll_period =
		K_MSEC(CONFIG_SHELL_BACKEND_SERIAL_RX_POLL_PERIOD);
	k_timer_start(&uart->rx_timer, poll_period, poll_period);
	return err != 0 ? err : result;
}

static int run_preemption_test(const struct shell *shell, size_t argc, char **argv)
{
	ARG_UNUSED(argc);
	ARG_UNUSED(argv);
	return run_measurement_command(shell, MEASURE_PREEMPTION);
}

static int run_response_jitter_test(const struct shell *shell, size_t argc, char **argv)
{
	ARG_UNUSED(argc);
	ARG_UNUSED(argv);
	return run_measurement_command(shell, MEASURE_JITTER);
}

static int run_irq_latency_test(const struct shell *shell, size_t argc, char **argv)
{
	ARG_UNUSED(argc);
	ARG_UNUSED(argv);
	return run_measurement_command(shell, MEASURE_IRQ);
}

static int run_preemption_and_jitter_test(const struct shell *shell, size_t argc, char **argv)
{
	ARG_UNUSED(argc);
	ARG_UNUSED(argv);
	return run_measurement_command(shell, MEASURE_BOTH);
}

SHELL_CMD_ARG_REGISTER(run_preemption_test, NULL,
		       "Run the high-priority task preemption measurement.",
		       run_preemption_test, 1, 0);
SHELL_CMD_ARG_REGISTER(run_response_jitter_test, NULL,
		       "Run the real-time task response-time jitter measurement.",
		       run_response_jitter_test, 1, 0);
SHELL_CMD_ARG_REGISTER(run_irq_latency_test, NULL,
		       "Run the interrupt entry latency measurement.",
		       run_irq_latency_test, 1, 0);
SHELL_CMD_ARG_REGISTER(run_preemption_and_jitter_test, NULL,
		       "Run preemption latency and response-time jitter measurements.",
		       run_preemption_and_jitter_test, 1, 0);
