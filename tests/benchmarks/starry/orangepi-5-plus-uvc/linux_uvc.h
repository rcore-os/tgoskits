// Linux benchmark capture through the kernel UVC driver, without claiming usbfs.
#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

struct linux_uvc;
// Data belongs to the dequeued buffer and is valid only during the callback.
typedef void (*linux_uvc_frame)(void *user, void *data, size_t size, uint32_t sequence);
struct linux_uvc *linux_uvc_open(unsigned width, unsigned height, unsigned fps);
int linux_uvc_start(struct linux_uvc *camera, linux_uvc_frame frame, void *user);
// Joins the capture worker before returning, including on stream errors.
int linux_uvc_stop(struct linux_uvc *camera);
void linux_uvc_close(struct linux_uvc *camera);

#ifdef __cplusplus
}
#endif
