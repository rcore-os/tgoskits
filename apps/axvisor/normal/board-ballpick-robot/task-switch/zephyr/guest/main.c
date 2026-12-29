#include <stdbool.h>
#include <stdint.h>

#include <zephyr/kernel.h>
#include <zephyr/kernel/internal/mm.h>
#include <zephyr/sys/printk.h>
#include <zephyr/shell/shell.h>
#include <zephyr/shell/shell_uart.h>
#include <zephyr/sys/sys_io.h>

#define GPIO3_BASE 0xfec40000UL
#define BUS_IOC_BASE 0xfd5f8000UL
#define GPIO3_A_IOMUX_L 0x60U
#define GPIO_SWPORT_DR_L 0x00U
#define GPIO_SWPORT_DDR_L 0x08U
#define GPIO_EXT_PORT 0x70U
#define GPIO3_A0_BIT 1U
#define GPIO3_A0_WRITE_MASK (GPIO3_A0_BIT << 16)

#define COOPERATIVE_PRIORITY (-2)
#define ROUNDS 10U
#define SWITCHES_PER_ROUND 100000000U
#define PAIRS_PER_ROUND (SWITCHES_PER_ROUND / 2U)
#define NS_PER_SEC 1000000000ULL

K_THREAD_STACK_DEFINE(peer_stack, 4096);
K_THREAD_STACK_DEFINE(bench_stack, 4096);
K_SEM_DEFINE(peer_ready, 0, 1);
K_SEM_DEFINE(peer_start, 0, 1);
static struct k_thread bench;
static int bench_result;
static struct k_thread peer;
static uintptr_t gpio3;

struct peak_sample {
	uint64_t cycles;
	uint64_t timer_ticks;
	uint32_t pair;
};

struct round_stats {
	uint64_t sum_cycles;
	uint64_t min_cycles;
	uint64_t sum_wall_ticks;
	struct peak_sample pmu_peak;
	struct peak_sample timer_peak;
};

#define SYSREG_READER(name) \
	static inline uint64_t bench_read_##name(void) \
	{ \
		uint64_t value; \
		__asm__ volatile("isb; mrs %0, " #name : "=r"(value) : : "memory"); \
		return value; \
	}

SYSREG_READER(midr_el1)
SYSREG_READER(mpidr_el1)
SYSREG_READER(CurrentEL)
SYSREG_READER(pmccntr_el0)
SYSREG_READER(pmccfiltr_el0)
SYSREG_READER(cntpct_el0)
SYSREG_READER(cntvct_el0)
SYSREG_READER(cntfrq_el0)

static void enable_pmu(void)
{
	const uint64_t filter = 0;
	const uint64_t enable = 1ULL << 31;
	const uint64_t control = (1ULL << 6) | (1ULL << 2) | 1;

	__asm__ volatile("msr pmccfiltr_el0, %0; msr pmcntenset_el0, %1; "
			 "msr pmcr_el0, %2; isb"
			 : : "r"(filter), "r"(enable), "r"(control) : "memory");
}

static void gpio_set(bool high)
{
	/* The write mask leaves the other outputs in GPIO bank 3 untouched. */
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

	k_mem_map_phys_bare(&gpio, GPIO3_BASE, 4096, K_MEM_CACHE_NONE | K_MEM_PERM_RW);
	k_mem_map_phys_bare(&ioc, BUS_IOC_BASE, 4096, K_MEM_CACHE_NONE | K_MEM_PERM_RW);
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
	sys_write32(GPIO3_A0_WRITE_MASK | GPIO3_A0_BIT, gpio3 + GPIO_SWPORT_DDR_L);

	if ((sys_read32(iomux) & 0xfU) != 0 ||
	    (sys_read32(gpio3 + GPIO_SWPORT_DDR_L) & GPIO3_A0_BIT) == 0) {
		k_mem_unmap_phys_bare(ioc, 4096);
		k_mem_unmap_phys_bare(gpio, 4096);
		gpio3 = 0;
		return false;
	}

	gpio_set(true);
	k_busy_wait(1);
	bool high = gpio_is_high();
	gpio_set(false);
	k_busy_wait(1);
	bool low = !gpio_is_high();
	k_mem_unmap_phys_bare(ioc, 4096);
	if (!high || !low) {
		k_mem_unmap_phys_bare(gpio, 4096);
		gpio3 = 0;
	}
	return high && low;
}

static uint64_t estimate_cpu_hz(uint64_t counter_hz)
{
	uint64_t wall_start = bench_read_cntvct_el0();
	uint64_t pmu_start = bench_read_pmccntr_el0();
	k_busy_wait(20000);
	uint64_t cycles = bench_read_pmccntr_el0() - pmu_start;
	uint64_t ticks = bench_read_cntvct_el0() - wall_start;

	return ticks ? cycles * counter_hz / ticks : 0;
}

static void switch_peer(void *arg1, void *arg2, void *arg3)
{
	ARG_UNUSED(arg1);
	ARG_UNUSED(arg2);
	ARG_UNUSED(arg3);
	k_sem_give(&peer_ready);
	k_sem_take(&peer_start, K_FOREVER);
	for (uint32_t pair = 0; pair < PAIRS_PER_ROUND; ++pair) {
		gpio_set(false);
		k_yield();
	}
}

static void measure_round(struct round_stats *result)
{
	struct round_stats stats = { .min_cycles = UINT64_MAX };

	for (uint32_t pair = 0; pair < PAIRS_PER_ROUND; ++pair) {
		uint64_t wall_start = bench_read_cntvct_el0();
		uint64_t pmu_start = bench_read_pmccntr_el0();
		k_yield();
		uint64_t cycles = bench_read_pmccntr_el0() - pmu_start;
		uint64_t wall = bench_read_cntvct_el0() - wall_start;
		gpio_set(true);

		stats.sum_cycles += cycles;
		stats.min_cycles = MIN(stats.min_cycles, cycles / 2U);
		stats.sum_wall_ticks += wall;
		if (cycles > stats.pmu_peak.cycles) {
			stats.pmu_peak = (struct peak_sample){cycles, wall, pair};
		}
		if (wall > stats.timer_peak.timer_ticks) {
			stats.timer_peak = (struct peak_sample){cycles, wall, pair};
		}
	}
	*result = stats;
}

static uint64_t ticks_to_ns(uint64_t ticks, uint64_t counter_hz)
{
	return ticks / counter_hz * NS_PER_SEC +
	       ticks % counter_hz * NS_PER_SEC / counter_hz;
}

static void print_peak(const char *counter, unsigned int round,
		       const struct peak_sample *sample)
{
	printk("ZEPHYR_TASK_SWITCH_PEAK counter=%s round=%u pair=%u "
	       "pmu_cycles=%llu timer_ticks=%llu\n",
	       counter, round, sample->pair, sample->cycles, sample->timer_ticks);
}

static int run_benchmark(void)
{
	uint64_t midr = bench_read_midr_el1();
	uint64_t mpidr = bench_read_mpidr_el1() & 0xffffff;
	unsigned int el = (unsigned int)(bench_read_CurrentEL() >> 2);
	printk("ZEPHYR_TASK_SWITCH_CORE mpidr=0x%llx midr=0x%llx el=%u\n", mpidr, midr, el);
	if (mpidr != 0x400 || ((midr >> 4) & 0xfffU) != 0xd0bU || el != 1U) {
		printk("BENCHER_MEASUREMENT_FAILED reason=wrong-cpu\n");
		return 1;
	}
	if (gpio3 == 0 && !gpio_setup()) {
		printk("BENCHER_GPIO_FAILED reason=gpio3-a0-readback\n");
		return 1;
	}
	printk("ZEPHYR_TASK_SWITCH_GPIO pin=GPIO3_A0 readback=high-low\n");

	enable_pmu();
	uint64_t counter_hz = bench_read_cntfrq_el0();
	uint64_t cpu_hz_before = estimate_cpu_hz(counter_hz);
	if (cpu_hz_before == 0) {
		printk("BENCHER_MEASUREMENT_FAILED reason=invalid-frequency\n");
		return 1;
	}
	printk("ZEPHYR_TASK_SWITCH_BEGIN rounds=%u samples_per_round=%u cpu_hz=%llu counter_hz=%llu\n",
	       ROUNDS, SWITCHES_PER_ROUND, cpu_hz_before, counter_hz);

	uint64_t total_cycles = 0;
	uint64_t total_ticks = 0;
	uint64_t min_cycles = UINT64_MAX;
	struct peak_sample pmu_peak = {0};
	struct peak_sample timer_peak = {0};
	unsigned int pmu_peak_round = 0;
	unsigned int timer_peak_round = 0;
	for (unsigned int round = 0; round < ROUNDS; ++round) {
		struct round_stats sample;
		printk("\n---------\nBencher: %u task switch count = %u\n", round,
		       SWITCHES_PER_ROUND);
		k_tid_t task = k_thread_create(&peer, peer_stack,
					       K_THREAD_STACK_SIZEOF(peer_stack), switch_peer,
					       NULL, NULL, NULL, COOPERATIVE_PRIORITY, 0,
					       K_NO_WAIT);
		k_sem_take(&peer_ready, K_FOREVER);

		/* Leave time for the inter-round UART output to drain. The delay
		 * is outside both the PMU samples and the physical-counter window.
		 */
		k_msleep(50);
		k_sem_give(&peer_start);
		uint64_t begin = bench_read_cntpct_el0();
		measure_round(&sample);
		uint64_t end = bench_read_cntpct_el0();
		gpio_set(false);

		if (k_thread_join(task, K_FOREVER) != 0 || end <= begin ||
		    sample.min_cycles == 0 || sample.sum_wall_ticks == 0) {
			printk("BENCHER_MEASUREMENT_FAILED reason=invalid-sample round=%u\n",
			       round);
			return -EIO;
		}
		uint64_t avg_ns = ticks_to_ns(sample.sum_wall_ticks, counter_hz) /
				  SWITCHES_PER_ROUND;
		uint64_t avg_cycles = sample.sum_cycles / SWITCHES_PER_ROUND;

		printk("\nBenchmark: switch\n"
		       "  Iterations: %u\n"
		       "  Benchmark total duration: %llu s\n"
		       "  Average timer nanoseconds: %llu ns\n"
		       "  Min CPU cycles: %llu\n"
		       "  Average CPU cycles: %llu\n"
		       "  Max CPU cycles: %llu\n",
		       SWITCHES_PER_ROUND, sample.sum_wall_ticks / counter_hz, avg_ns,
		       sample.min_cycles, avg_cycles, sample.pmu_peak.cycles / 2U);
		printk("ZEPHYR_TASK_SWITCH_WINDOW round=%u begin=%llu end=%llu\n",
		       round, begin, end);
		printk("ZEPHYR_TASK_SWITCH_ROUND index=%u switches=%u avg_cycles=%llu "
		       "min_cycles=%llu max_cycles=%llu avg_roundtrip_ns=%llu "
		       "max_roundtrip_ns=%llu\n",
		       round, SWITCHES_PER_ROUND, avg_cycles, sample.min_cycles,
		       sample.pmu_peak.cycles / 2U,
		       ticks_to_ns(sample.sum_wall_ticks, counter_hz) / PAIRS_PER_ROUND,
		       ticks_to_ns(sample.timer_peak.timer_ticks, counter_hz));
		total_cycles += sample.sum_cycles;
		total_ticks += sample.sum_wall_ticks;
		min_cycles = MIN(min_cycles, sample.min_cycles);
		if (sample.pmu_peak.cycles > pmu_peak.cycles) {
			pmu_peak = sample.pmu_peak;
			pmu_peak_round = round;
		}
		if (sample.timer_peak.timer_ticks > timer_peak.timer_ticks) {
			timer_peak = sample.timer_peak;
			timer_peak_round = round;
		}
	}

	uint64_t cpu_hz_after = estimate_cpu_hz(counter_hz);
	uint64_t max_cycles = pmu_peak.cycles / 2U;
	print_peak("pmu", pmu_peak_round, &pmu_peak);
	print_peak("timer", timer_peak_round, &timer_peak);

	printk("ZEPHYR_TASK_SWITCH_SUMMARY rounds=%u samples_per_round=%u avg_cycles=%llu "
	       "min_cycles=%llu max_cycles=%llu avg_roundtrip_ns=%llu max_roundtrip_ns=%llu "
	       "cpu_hz_before=%llu cpu_hz_after=%llu pmccfiltr=0x%llx\n",
	       ROUNDS, SWITCHES_PER_ROUND, total_cycles / (ROUNDS * SWITCHES_PER_ROUND),
	       min_cycles, max_cycles, ticks_to_ns(total_ticks, counter_hz) /
		       (ROUNDS * PAIRS_PER_ROUND),
	       ticks_to_ns(timer_peak.timer_ticks, counter_hz), cpu_hz_before, cpu_hz_after,
	       bench_read_pmccfiltr_el0());
	if (cpu_hz_after == 0 || max_cycles > 800) {
		printk("BENCHER_MEASUREMENT_FAILED reason=%s max_cycles=%llu\n",
		       cpu_hz_after ? "cycle-limit" : "invalid-frequency", max_cycles);
		return -EIO;
	}
	printk("Bencher end\n");
	return 0;
}

static void bench_thread(void *arg1, void *arg2, void *arg3)
{
	ARG_UNUSED(arg1);
	ARG_UNUSED(arg2);
	ARG_UNUSED(arg3);
	bench_result = run_benchmark();
}

static int run_task_switch(const struct shell *shell, size_t argc, char **argv)
{
	ARG_UNUSED(argc);
	ARG_UNUSED(argv);
	if (shell != shell_backend_uart_get_ptr()) {
		return -ENOTSUP;
	}

	/* The command is already parsed and will return only after the benchmark.
	 * Suspend the shell's periodic UART RX timer so it cannot interrupt a sample.
	 */
	struct shell_uart_polling *uart = shell->iface->ctx;
	k_timer_stop(&uart->rx_timer);
	k_tid_t task = k_thread_create(&bench, bench_stack, K_THREAD_STACK_SIZEOF(bench_stack),
				       bench_thread, NULL, NULL, NULL, COOPERATIVE_PRIORITY,
				       0, K_NO_WAIT);
	k_thread_join(task, K_FOREVER);
	if (gpio3 != 0) {
		gpio_set(false);
		k_mem_unmap_phys_bare((uint8_t *)gpio3, 4096);
		gpio3 = 0;
	}
	const k_timeout_t poll_period = K_MSEC(CONFIG_SHELL_BACKEND_SERIAL_RX_POLL_PERIOD);
	k_timer_start(&uart->rx_timer, poll_period, poll_period);
	return bench_result;
}

SHELL_CMD_ARG_REGISTER(run_task_switch, NULL, "Run ten task-switch measurement rounds.",
		       run_task_switch, 1, 0);
