#ifndef ARCEOS_FREERTOS_TASK_H
#define ARCEOS_FREERTOS_TASK_H

#include <FreeRTOS.h>
#include <task.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ArceOS extension, not a FreeRTOS-Kernel API. Waits for normal task exit; it
 * does not terminate a running task. Call from a task that can block, with a
 * live owning handle returned by xTaskCreate. The caller must own the handle
 * uniquely and synchronize with all other task and IRQ users before calling.
 * pdPASS consumes the handle; no copy may be used afterwards. A null handle,
 * self-join or failed context/wait check returns pdFAIL without consuming it.
 * Physical reclamation may finish later in the scheduler's reaper. */
BaseType_t xArceosTaskJoinAndDelete(TaskHandle_t task);

#ifdef __cplusplus
}
#endif

#endif /* ARCEOS_FREERTOS_TASK_H */
