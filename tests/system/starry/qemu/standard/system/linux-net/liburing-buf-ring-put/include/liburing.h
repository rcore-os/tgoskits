/* Minimal Linux UAPI adapter for test/buf-ring-put.c only.
 * No SQEs or CQEs are used by this case. Linux performs all ring operations.
 */
#pragma once
#include <errno.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <unistd.h>

#define IORING_OFF_PBUF_RING 0x80000000ULL
#define IORING_OFF_PBUF_SHIFT 16
#define IOU_PBUF_RING_MMAP 1
struct io_uring { int ring_fd; };
struct io_uring_buf {
    uint64_t addr;
    uint32_t len;
    uint16_t bid, reserved;
};
struct io_uring_buf_reg {
    uint64_t ring_addr;
    uint32_t ring_entries;
    uint16_t bgid, flags;
    uint32_t min_left, reserved[5];
};
_Static_assert(sizeof(struct io_uring_buf) == 16 &&
               sizeof(struct io_uring_buf_reg) == 40, "buffer ring ABI");

static inline int io_uring_queue_init(unsigned entries, struct io_uring *ring,
                                      unsigned flags)
{
    /* All four Starry target ABIs use a 120-byte io_uring_params. */
    struct { uint32_t sq, cq, flags, rest[27]; } params = { .flags = flags };
    ring->ring_fd = syscall(SYS_io_uring_setup, entries, &params);
    return ring->ring_fd < 0 ? -errno : 0;
}

static inline int io_uring_register_buf_ring(struct io_uring *ring,
                                              struct io_uring_buf_reg *reg,
                                              unsigned flags)
{
    reg->flags |= flags;
    int ret = syscall(SYS_io_uring_register, ring->ring_fd, 22, reg, 1);
    return ret < 0 ? -errno : ret;
}

static inline int io_uring_unregister_buf_ring(struct io_uring *ring, int bgid)
{
    struct io_uring_buf_reg reg = { .bgid = bgid };
    int ret = syscall(SYS_io_uring_register, ring->ring_fd, 23, &reg, 1);
    return ret < 0 ? -errno : ret;
}

static inline void io_uring_queue_exit(struct io_uring *ring)
{
    close(ring->ring_fd);
}
