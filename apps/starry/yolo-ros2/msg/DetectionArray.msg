# Detection set for one frame: the downstream half of the pipeline.
#
# The publisher publishes one message per processed frame, even when the set is
# empty (count=0), so a consumer can measure per-frame latency without guessing
# whether a frame was dropped or simply had no objects.
builtin_interfaces/Time stamp
uint32 frame_id
uint32 width
uint32 height
Detection[] detections
