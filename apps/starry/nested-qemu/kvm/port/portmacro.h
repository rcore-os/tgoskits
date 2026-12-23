#pragma once
#include <stdint.h>
typedef int32_t BaseType_t;
typedef uint32_t UBaseType_t;
typedef uint32_t StackType_t;
typedef uint32_t TickType_t;
#define portMAX_DELAY UINT32_MAX
#define portSTACK_GROWTH (-1)
#define portBYTE_ALIGNMENT 8
#define portTICK_PERIOD_MS (1000 / configTICK_RATE_HZ)
extern void switch_task(void);
#define portYIELD() switch_task()
/* All threads run cooperatively with IF clear. No asynchronous ISRs. */
#define portDISABLE_INTERRUPTS() __asm__ volatile ("cli" ::: "memory")
#define portENABLE_INTERRUPTS() __asm__ volatile ("" ::: "memory")
#define portENTER_CRITICAL() portDISABLE_INTERRUPTS()
#define portEXIT_CRITICAL() portENABLE_INTERRUPTS()
#define portNOP() __asm__ volatile("nop")
#define portTASK_FUNCTION_PROTO(fn,arg) void fn(void *arg)
#define portTASK_FUNCTION(fn,arg) void fn(void *arg)
