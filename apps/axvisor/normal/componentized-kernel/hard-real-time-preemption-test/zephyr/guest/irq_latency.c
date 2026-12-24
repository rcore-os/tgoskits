#include <stdbool.h>
#include <stdint.h>

#include <zephyr/arch/cpu.h>
#include <zephyr/arch/arm64/timer.h>
#include <zephyr/irq.h>
#include <zephyr/kernel.h>
#include <zephyr/sw_isr_table.h>
#include <zephyr/sys/atomic.h>

#include "irq_latency.h"

static struct _isr_table_entry saved_isr;
static atomic_t installed;
static atomic_t active;
static struct irq_latency_stats stats;

static inline uint64_t read_cntvct(void)
{
	uint64_t value;

	__asm__ volatile("isb; mrs %0, cntvct_el0" : "=r"(value) : : "memory");
	return value;
}

static inline uint64_t read_cntv_cval(void)
{
	uint64_t value;

	__asm__ volatile("isb; mrs %0, cntv_cval_el0" : "=r"(value) : : "memory");
	return value;
}

static void irq_latency_isr(const void *arg)
{
	ARG_UNUSED(arg);

	uint64_t t1 = read_cntvct();
	uint64_t t0 = read_cntv_cval();

	if (atomic_get(&active)) {
		if (t1 >= t0) {
			uint64_t latency = t1 - t0;

			if (stats.samples == 0 || latency < stats.min_ticks) {
				stats.min_ticks = latency;
			}
			if (latency > stats.max_ticks) {
				stats.max_ticks = latency;
			}
			stats.sum_ticks += latency;
			stats.samples++;
		} else {
			stats.skipped++;
		}
	}

	saved_isr.isr(saved_isr.arg);
}

void irq_latency_install(void)
{
	unsigned int key = irq_lock();

	if (!atomic_get(&installed)) {
		saved_isr = _sw_isr_table[ARM_ARCH_TIMER_IRQ];
		atomic_set(&active, 0);
		z_isr_install(ARM_ARCH_TIMER_IRQ, irq_latency_isr, NULL);
		atomic_set(&installed, 1);
	}

	irq_unlock(key);
}

void irq_latency_uninstall(void)
{
	unsigned int key = irq_lock();

	if (atomic_get(&installed)) {
		atomic_set(&active, 0);
		z_isr_install(ARM_ARCH_TIMER_IRQ, saved_isr.isr, saved_isr.arg);
		atomic_set(&installed, 0);
	}

	irq_unlock(key);
}

void irq_latency_begin_round(void)
{
	unsigned int key = irq_lock();

	stats.min_ticks = UINT64_MAX;
	stats.max_ticks = 0;
	stats.sum_ticks = 0;
	stats.samples = 0;
	stats.skipped = 0;
	atomic_set(&active, 1);

	irq_unlock(key);
}

void irq_latency_end_round(void)
{
	unsigned int key = irq_lock();

	atomic_set(&active, 0);

	irq_unlock(key);
}

void irq_latency_get_stats(struct irq_latency_stats *out)
{
	unsigned int key = irq_lock();

	*out = stats;

	irq_unlock(key);
}
