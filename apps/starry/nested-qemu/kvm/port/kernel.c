#include "FreeRTOS.h"
#include "task.h"
#include "queue.h"
#include <string.h>

static void output(unsigned char c) { __asm__ volatile ("outb %0,$0xe9" :: "a"(c)); }
static void finish(unsigned char code)
{
    __asm__ volatile("outb %0,$0xf4" :: "a"(code));
    for (;;) __asm__ volatile ("hlt");
}

void fail(void) { output('!'); finish(1); }

void *memcpy(void *dst, const void *src, size_t n)
{
    unsigned char *p = dst;
    const unsigned char *q = src;
    while (n--) *p++ = *q++;
    return dst;
}
void *memset(void *dst, int v, size_t n)
{
    unsigned char *p = dst;
    while (n--) *p++ = v;
    return dst;
}

StackType_t *pxPortInitialiseStack(StackType_t *top, TaskFunction_t fn, void *arg)
{
    *top-- = (uintptr_t)arg;
    *top-- = (uintptr_t)fail;
    *top-- = (uintptr_t)fn;
    for (unsigned i = 0; i < 4; ++i) *top-- = 0;
    return top + 1;
}

BaseType_t xPortStartScheduler(void)
{
    extern void first_task(void);
    first_task();
    return pdFALSE;
}
void vPortEndScheduler(void) { fail(); }

static QueueHandle_t queue;
static StaticQueue_t control;
static uint8_t slot[sizeof(unsigned)];
static StaticTask_t tasks[2];
static StackType_t stacks[2][512];
static volatile unsigned consumed;

static void workload(void *arg)
{
    (void)arg;
    for (unsigned i = 1; i <= QUEUE_ROUNDS; i++) {
        configASSERT(xQueueSend(queue, &i, 0) == pdPASS);
        taskYIELD();
        configASSERT(consumed == i);
    }
    output('Q');
    if (RUN_INTEGER) {
        uint32_t v = 1;
        for (unsigned i = 0; i < 100000000; i++) v = v * 1664525u + 1013904223u;
        configASSERT(v == 0xcf434901u);
    }
    output('K');
    finish(0x2a);
}

static void receiver(void *arg)
{
    (void)arg;
    for (;;) {
        unsigned value;
        configASSERT(xQueueReceive(queue, &value, 0) == pdTRUE);
        configASSERT(value == consumed + 1);
        consumed = value;
        taskYIELD();
    }
}

void kernel(void)
{
    if (QUEUE_ROUNDS) {
        queue = xQueueCreateStatic(1, sizeof(unsigned), slot, &control);
        configASSERT(queue);
        configASSERT(xTaskCreateStatic(receiver, "rx", 512, NULL, 1, stacks[0], &tasks[0]));
        configASSERT(xTaskCreateStatic(workload, "tx", 512, NULL, 1, stacks[1], &tasks[1]));
    } else {
        configASSERT(xTaskCreateStatic(workload, "solo", 512, NULL, 1, stacks[0], &tasks[0]));
    }
    output('F');
    vTaskStartScheduler();
    fail();
}
