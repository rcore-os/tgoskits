#include "test_framework.h"
#include <stdint.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

/* Minimal Linux UAPI layout for guest sysroots without linux/io_uring.h. */
#define IORING_OFF_SQ_RING 0
#define IORING_OFF_CQ_RING 0x8000000
#define IORING_OFF_SQES 0x10000000
#define IORING_OP_NOP 0

struct ring_offsets {
    uint32_t head, tail, ring_mask, ring_entries;
};

struct io_uring_params {
    uint32_t sq_entries, cq_entries, unused[8];
    struct {
        struct ring_offsets ring;
        uint32_t flags, dropped, array, reserved[3];
    } sq_off;
    struct {
        struct ring_offsets ring;
        uint32_t overflow, cqes, reserved[4];
    } cq_off;
};

struct io_uring_sqe {
    uint8_t opcode, unused[31];
    uint64_t user_data, pad[3];
};

struct io_uring_cqe {
    uint64_t user_data;
    int32_t res;
    uint32_t flags;
};

_Static_assert(sizeof(struct io_uring_params) == 120, "io_uring_params size");
_Static_assert(sizeof(struct io_uring_sqe) == 64, "SQE size");
_Static_assert(sizeof(struct io_uring_cqe) == 16, "CQE size");

static uint32_t *field(uint8_t *base, uint32_t offset)
{
    return (uint32_t *)(base + offset);
}

static int ring_ready(uint8_t *base, struct ring_offsets off, uint32_t entries)
{
    uint32_t size = *field(base, off.ring_entries);
    uint32_t mask = *field(base, off.ring_mask);
    uint32_t head = *field(base, off.head);
    uint32_t tail = *field(base, off.tail);
    CHECK_RET(size, entries, "mapped ring capacity matches setup");
    CHECK_RET(mask, entries - 1, "mapped ring mask");
    CHECK(head == 0 && tail == 0, "new ring is empty");
    return size == entries && mask == entries - 1 && head == 0 && tail == 0;
}

static void check_ring(int flags)
{
    struct io_uring_params p = {0};
    int fd = syscall(SYS_io_uring_setup, 128, &p);
    CHECK(fd >= 0, "io_uring_setup");
    if (fd < 0)
        return;

    CHECK_RET(p.sq_entries, 128, "submission queue size");
    CHECK_RET(p.cq_entries, 256, "completion queue size");
    if (p.sq_entries != 128 || p.cq_entries != 256)
        goto close_ring;

    size_t sq_len = p.sq_off.array + p.sq_entries * sizeof(uint32_t);
    size_t cq_len = p.cq_off.cqes + p.cq_entries * sizeof(struct io_uring_cqe);
    size_t sqes_len = p.sq_entries * sizeof(struct io_uring_sqe);
    int prot = PROT_READ | PROT_WRITE;
    uint8_t *sq = mmap(NULL, sq_len, prot, flags, fd, IORING_OFF_SQ_RING);
    CHECK(sq != MAP_FAILED, "map SQ");
    uint8_t *cq = mmap(NULL, cq_len, prot, flags, fd, IORING_OFF_CQ_RING);
    CHECK(cq != MAP_FAILED, "map CQ");
    struct io_uring_sqe *sqes = mmap(NULL, sqes_len, prot, flags, fd, IORING_OFF_SQES);
    CHECK(sqes != MAP_FAILED, "map SQEs");
    if (sq == MAP_FAILED || cq == MAP_FAILED || sqes == MAP_FAILED)
        goto unmap;

    int sq_ready = ring_ready(sq, p.sq_off.ring, p.sq_entries);
    int cq_ready = ring_ready(cq, p.cq_off.ring, p.cq_entries);
    if (!sq_ready || !cq_ready)
        goto unmap;

    /* A nonzero index exercises both the SQ array and the SQE mapping. */
    const uint64_t tag = UINT64_C(0x123456789abcdef0);
    uint32_t index = p.sq_entries - 1;
    sqes[index] = (struct io_uring_sqe){.opcode = IORING_OP_NOP, .user_data = tag};
    *field(sq, p.sq_off.array) = index;
    __atomic_store_n(field(sq, p.sq_off.ring.tail), 1, __ATOMIC_RELEASE);
    CHECK_RET(syscall(SYS_io_uring_enter, fd, 1, 0, 0, NULL, 0), 1, "submit NOP");
    CHECK_RET(__atomic_load_n(field(sq, p.sq_off.ring.head), __ATOMIC_ACQUIRE), 1,
              "kernel consumed SQ entry");
    uint32_t tail = __atomic_load_n(field(cq, p.cq_off.ring.tail), __ATOMIC_ACQUIRE);
    CHECK_RET(tail, 1, "kernel published CQ entry");
    if (tail == 1) {
        struct io_uring_cqe *cqe = (struct io_uring_cqe *)(cq + p.cq_off.cqes);
        CHECK_RET(cqe->res, 0, "NOP succeeded");
        CHECK(cqe->user_data == tag, "CQE preserves SQE user_data");
        __atomic_store_n(field(cq, p.cq_off.ring.head), 1, __ATOMIC_RELEASE);
    }

unmap:
    if (sqes != MAP_FAILED)
        CHECK_CLEANUP(munmap(sqes, sqes_len) == 0, "unmap SQEs");
    if (cq != MAP_FAILED)
        CHECK_CLEANUP(munmap(cq, cq_len) == 0, "unmap CQ");
    if (sq != MAP_FAILED)
        CHECK_CLEANUP(munmap(sq, sq_len) == 0, "unmap SQ");
close_ring:
    CHECK_CLEANUP(close(fd) == 0, "close ring");
}

int main(void)
{
    TEST_START("io-uring-shared-ring");
    check_ring(MAP_SHARED);
    check_ring(MAP_SHARED | MAP_POPULATE);
    TEST_DONE();
}
