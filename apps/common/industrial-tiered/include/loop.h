/* SPDX-License-Identifier: Apache-2.0 */

#ifndef TGOS_INDUSTRIAL_TIERED_H_
#define TGOS_INDUSTRIAL_TIERED_H_

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/*
 * Linux mapping helper implemented by apps/linux/industrial-tiered/main.c.
 * The Linux application objects are built with:
 *   -fPIC -O2 -Iapps/common/industrial-tiered/include
 * They are linked without main() into the OpenPLC program shared object.
 */
int industrial_tiered_linux_map(const char *backend,
                                volatile void **mapping_out,
                                const char **reason_out);

/* Called once per OpenPLC 10 ms scan from the compiled ST Program::run(). */
void bench_scan(void);

/* PID entry supplied by the compiled ST side; C linkage is required. */
int32_t bench_pid(int32_t target, int32_t feedback, int32_t integral,
                  int32_t prev_error, int32_t enable, int32_t fault,
                  int32_t *next_integral, int32_t *next_error);

/* Run the real-time Zephyr device side on the mapped 256 KiB IVSHMEM BAR2. */
int industrial_tiered_run(volatile void *bar2, const char *backend);

#ifdef __cplusplus
}
#endif

#endif /* TGOS_INDUSTRIAL_TIERED_H_ */
