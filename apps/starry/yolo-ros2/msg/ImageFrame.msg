# One camera frame, raw interleaved RGB (3 bytes per pixel, row-major).
#
# StarryOS has no JPEG decoder during bring-up, so the simulator side publishes
# the bytes exactly as they were decoded from a P6 PPM on the host. A real
# camera node would fill the same buffer type with the same layout, which is why
# the inference stage never sees the transport.
uint32 width
uint32 height
# Monotonic frame counter, so the subscriber can report which frame it ran on.
uint32 frame_id
uint8[] data
