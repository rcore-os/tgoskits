#ifndef HARD_RT_IRQ_LATENCY_H_
#define HARD_RT_IRQ_LATENCY_H_

#include <stdint.h>

struct irq_latency_stats {
	uint64_t min_ticks;
	uint64_t max_ticks;
	uint64_t sum_ticks;
	uint32_t samples;
	uint32_t skipped;
};

void irq_latency_install(void);
void irq_latency_uninstall(void);
void irq_latency_begin_round(void);
void irq_latency_end_round(void);
void irq_latency_get_stats(struct irq_latency_stats *stats);

#endif /* HARD_RT_IRQ_LATENCY_H_ */
