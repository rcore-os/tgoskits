#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { \
    fprintf(stderr, "uring-network FAIL line %d: %s errno=%d\n", __LINE__, #x, errno); \
    exit(1); \
} } while (0)

#ifndef SYS_io_uring_setup
#define SYS_io_uring_setup 425
#define SYS_io_uring_enter 426
#define SYS_io_uring_register 427
#endif

/* These UAPI layouts are also used with musl sysroots lacking linux/io_uring.h. */
struct offsets {
    uint32_t head, tail, mask, entries, word4, cqes, array, reserved;
    uint64_t user_addr;
};
struct params {
    uint32_t sq_entries, cq_entries, flags, cpu, idle, features, wq_fd, reserved[3];
    struct offsets sq, cq;
};
struct sqe {
    uint8_t op, flags;
    uint16_t priority;
    int32_t fd;
    uint64_t off, addr;
    uint32_t len, op_flags;
    uint64_t tag;
    uint16_t group, personality;
    uint32_t file_index;
    uint64_t extra[2];
};
struct cqe { uint64_t tag; int32_t res; uint32_t flags; };
struct buffer { uint64_t addr; uint32_t len; uint16_t id, tail; };
struct registration {
    uint64_t addr;
    uint32_t entries;
    uint16_t group, flags;
    uint64_t reserved[3];
};
_Static_assert(sizeof(struct params) == 120 && sizeof(struct sqe) == 64 &&
               sizeof(struct cqe) == 16 && sizeof(struct registration) == 40, "ring ABI");

enum { RECVMSG = 10, CANCEL = 14, SEND = 26, RECV = 27, PROVIDE = 31,
       SELECT_BUFFER = 32, MULTISHOT = 2, BUFFER = 1, MORE = 2 };

static struct params params;
static int ring;
static unsigned char *sq, *cq;
static struct sqe *sqes;
#define WORD(base, off) ((uint32_t *)((base) + (off)))
#define LOAD(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define STORE(p, v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)

static void submit(struct sqe entry)
{
    uint32_t *tail = WORD(sq, params.sq.tail);
    uint32_t pos = LOAD(tail);
    uint32_t slot = pos & *WORD(sq, params.sq.mask);
    sqes[slot] = entry;
    WORD(sq, params.sq.array)[slot] = slot;
    STORE(tail, pos + 1);
    CHECK(syscall(SYS_io_uring_enter, ring, 1, 0, 0, NULL, 0) == 1);
}

/* Poll without another enter. A parked socket operation must wake its ring. */
static struct cqe completion(void)
{
    struct pollfd pfd = { .fd = ring, .events = POLLIN };
    CHECK(poll(&pfd, 1, 5000) == 1 && (pfd.revents & POLLIN));
    uint32_t *head = WORD(cq, params.cq.head);
    uint32_t pos = LOAD(head);
    CHECK(pos != LOAD(WORD(cq, params.cq.tail)));
    struct cqe *events = (struct cqe *)(cq + params.cq.cqes);
    struct cqe event = events[pos & *WORD(cq, params.cq.mask)];
    STORE(head, pos + 1);
    return event;
}

static void pair(int fd[2])
{
    struct sockaddr_in address = {
        .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)
    };
    socklen_t size = sizeof(address);
    fd[0] = socket(AF_INET, SOCK_DGRAM, 0);
    fd[1] = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(fd[0] >= 0 && fd[1] >= 0);
    CHECK(bind(fd[0], (struct sockaddr *)&address, size) == 0);
    CHECK(getsockname(fd[0], (struct sockaddr *)&address, &size) == 0);
    CHECK(connect(fd[1], (struct sockaddr *)&address, size) == 0);
}

static void provided_buffers(void)
{
    int fd[2];
    pair(fd);
    char buffers[2][16] = {{0}};
    submit((struct sqe){ .op = PROVIDE, .fd = 2, .addr = (uintptr_t)buffers,
                         .off = 41, .len = 16, .group = 7, .tag = 1 });
    struct cqe event = completion();
    CHECK(event.tag == 1 && event.res == 0);
    submit((struct sqe){ .op = RECV, .fd = fd[0], .flags = SELECT_BUFFER,
                         .priority = MULTISHOT, .group = 7, .tag = 2 });
    for (int i = 0; i < 2; ++i) {
        char byte = 'A' + i;
        CHECK(send(fd[1], &byte, 1, 0) == 1);
        event = completion();
        CHECK(event.tag == 2 && event.res == 1);
        CHECK((event.flags & (BUFFER | MORE)) == (BUFFER | MORE));
        CHECK((event.flags >> 16) == 41u + (unsigned)i);
        CHECK(buffers[i][0] == byte);
    }
    CHECK(send(fd[1], "C", 1, 0) == 1);
    event = completion();
    CHECK(event.tag == 2 && event.res == -ENOBUFS && !(event.flags & (BUFFER | MORE)));
    CHECK(buffers[0][0] == 'A' && buffers[1][0] == 'B');
    CHECK(close(fd[0]) == 0 && close(fd[1]) == 0);
}

static void registered_ring(void)
{
    int fd[2];
    pair(fd);
    struct buffer *descs = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(descs != MAP_FAILED);
    struct registration reg = { .addr = (uintptr_t)descs, .entries = 2, .group = 8 };
    CHECK(syscall(SYS_io_uring_register, ring, 22, &reg, 1) == 0);
    unsigned char storage[2][128] = {{0}};
    for (unsigned i = 0; i < 2; ++i)
        descs[i] = (struct buffer){ .addr = (uintptr_t)storage[i], .len = 128, .id = 60 + i };
    STORE(&descs[0].tail, 2);
    struct msghdr msg = { .msg_namelen = sizeof(struct sockaddr_in) };
    submit((struct sqe){ .op = RECVMSG, .fd = fd[0], .flags = SELECT_BUFFER,
                         .priority = MULTISHOT, .group = 8, .tag = 3,
                         .addr = (uintptr_t)&msg, .len = 1 });
    submit((struct sqe){ .op = SEND, .fd = fd[1], .addr = (uintptr_t)"xyz", .len = 3, .tag = 4 });
    struct cqe event = completion(), sent = completion();
    if (event.tag == 4) {
        struct cqe tmp = sent;
        sent = event;
        event = tmp;
    }
    CHECK(sent.tag == 4 && sent.res == 3);
    CHECK(event.tag == 3 && event.res == 35);
    CHECK((event.flags & (BUFFER | MORE)) == (BUFFER | MORE) && event.flags >> 16 == 60);
    uint32_t header[4];
    memcpy(header, storage[0], sizeof(header));
    CHECK(header[0] == sizeof(struct sockaddr_in) && header[1] == 0 && header[2] == 3);
    CHECK(memcmp(storage[0] + 32, "xyz", 3) == 0);
    submit((struct sqe){ .op = CANCEL, .fd = -1, .addr = 3, .tag = 5 });
    struct cqe first = completion(), second = completion();
    struct cqe cancelled = first.tag == 3 ? first : second;
    struct cqe ack = first.tag == 5 ? first : second;
    CHECK(cancelled.tag == 3 && cancelled.res == -ECANCELED && !(cancelled.flags & MORE));
    CHECK(ack.tag == 5 && ack.res == 0);
    reg.addr = 0;
    reg.entries = 0;
    CHECK(syscall(SYS_io_uring_register, ring, 23, &reg, 1) == 0);
    CHECK(munmap(descs, 4096) == 0);
    CHECK(close(fd[0]) == 0 && close(fd[1]) == 0);
}

int main(void)
{
    ring = syscall(SYS_io_uring_setup, 8, &params);
    CHECK(ring >= 0);
    size_t sq_bytes = params.sq.array + 4 * params.sq_entries;
    size_t cq_bytes = params.cq.cqes + sizeof(struct cqe) * params.cq_entries;
    size_t entries_bytes = sizeof(struct sqe) * params.sq_entries;
    sq = mmap(NULL, sq_bytes, PROT_READ | PROT_WRITE, MAP_SHARED, ring, 0);
    cq = mmap(NULL, cq_bytes, PROT_READ | PROT_WRITE, MAP_SHARED, ring, 0x08000000);
    sqes = mmap(NULL, entries_bytes, PROT_READ | PROT_WRITE, MAP_SHARED, ring, 0x10000000);
    CHECK(sq != MAP_FAILED && cq != MAP_FAILED && sqes != MAP_FAILED);
    provided_buffers();
    registered_ring();
    CHECK(munmap(sq, sq_bytes) == 0 && munmap(cq, cq_bytes) == 0);
    CHECK(munmap(sqes, entries_bytes) == 0 && close(ring) == 0);
    puts("uring-network PASS");
    return 0;
}
