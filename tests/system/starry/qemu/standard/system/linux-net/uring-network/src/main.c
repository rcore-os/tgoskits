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

enum { SENDMSG = 9, RECVMSG = 10, CANCEL = 14, CONNECT = 16, SEND = 26, RECV = 27, PROVIDE = 31, REMOVE = 32,
       SELECT_BUFFER = 32, MULTISHOT = 2, BUFFER = 1, MORE = 2 };

static struct params params;
static int ring;
static unsigned char *sq, *cq;
static struct sqe *sqes;
#define WORD(base, off) ((uint32_t *)((base) + (off)))
#define LOAD(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define STORE(p, v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)

static void enqueue(struct sqe entry)
{
    uint32_t *tail = WORD(sq, params.sq.tail);
    uint32_t pos = LOAD(tail);
    uint32_t slot = pos & *WORD(sq, params.sq.mask);
    sqes[slot] = entry;
    WORD(sq, params.sq.array)[slot] = slot;
    STORE(tail, pos + 1);
}

static void submit(struct sqe entry)
{
    enqueue(entry);
    CHECK(syscall(SYS_io_uring_enter, ring, 1, 0, 0, NULL, 0) == 1);
}

/* Poll without another enter. A parked socket operation must wake its ring. */
#define completion() completion_at(__LINE__)
static struct cqe completion_at(unsigned line)
{
    struct pollfd pfd = { .fd = ring, .events = POLLIN };
    int polled = poll(&pfd, 1, 5000);
    if (polled != 1 || !(pfd.revents & POLLIN))
        fprintf(stderr, "CQ wait at line %u returned %d, revents=%#x, head=%u tail=%u\n",
                line, polled, pfd.revents, LOAD(WORD(cq, params.cq.head)), LOAD(WORD(cq, params.cq.tail)));
    CHECK(polled == 1 && (pfd.revents & POLLIN));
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
    submit((struct sqe){ .op = REMOVE, .fd = 1, .group = 7, .tag = 40 });
    struct cqe removed = completion();
    CHECK(removed.tag == 40 && removed.res == -ENOENT);
    submit((struct sqe){ .op = PROVIDE, .fd = 2, .addr = (uintptr_t)buffers,
                         .off = 10, .len = 16, .group = 7, .tag = 41 });
    removed = completion();
    CHECK(removed.tag == 41 && removed.res == 0);
    for (int i = 0; i < 2; i++) {
        submit((struct sqe){ .op = REMOVE, .fd = 3, .group = 7, .tag = 42 });
        removed = completion();
        CHECK(removed.tag == 42 && removed.res == (i == 0 ? 2 : 0));
    }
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
    uint32_t status[10] = {8};
    CHECK(syscall(SYS_io_uring_register, ring, 26, status, 1) == 0);
    CHECK(status[1] == 1);
    status[2] = 1;
    CHECK(syscall(SYS_io_uring_register, ring, 26, status, 1) == -1 && errno == EINVAL);
    CHECK(syscall(SYS_io_uring_register, ring, 23, &reg, 1) == 0);
    CHECK(munmap(descs, 4096) == 0);
    CHECK(close(fd[0]) == 0 && close(fd[1]) == 0);
}

/* Raw SQEs for the contracts in liburing-2.15 test/link-timeout.c,
 * test/timeout.c, test/accept.c and test/cq-overflow.c. */
static void expect_pair(uint64_t tag, int result, uint64_t other, int second)
{
    struct cqe a = completion(), b = completion();
    if (a.tag == other) {
        struct cqe tmp = a;
        a = b;
        b = tmp;
    }
    CHECK(a.tag == tag && a.res == result && !(a.flags & MORE));
    CHECK(b.tag == other && b.res == second && !(b.flags & MORE));
}

static void timeouts(void)
{
    int64_t ts[2] = { 0, 1000000 };
    struct sqe timer = { .op = 11, .fd = -1, .addr = (uintptr_t)ts, .len = 1, .tag = 10 };
    submit(timer);
    struct cqe event = completion();
    CHECK(event.tag == 10 && event.res == -ETIME && !event.flags);
    ts[0] = 60;
    timer.off = 1;
    submit(timer);
    submit((struct sqe){ .tag = 11 });
    expect_pair(10, 0, 11, 0);
    timer.off = 0;
    submit(timer);
    submit((struct sqe){ .op = 12, .fd = -1, .addr = 10, .tag = 12 });
    expect_pair(10, -ECANCELED, 12, 0);

    int64_t soon[2] = {0, 1000000};
    submit(timer);
    submit((struct sqe){ .op = 12, .fd = -1, .addr = 10, .tag = 14,
                         .op_flags = 2, .off = (uintptr_t)soon });
    CHECK(syscall(SYS_io_uring_enter, ring, 0, 2, 1, NULL, 0) == 0);
    expect_pair(10, -ETIME, 14, 0);
    int fd[2];
    pair(fd);
    char byte = 0;
    struct sqe recv = { .op = RECV, .flags = 4, .fd = fd[0], .addr = (uintptr_t)&byte,
                        .len = 1, .tag = 13 };
    timer.op = 15;
    ts[0] = 0;
    enqueue(recv);
    enqueue(timer);
    CHECK(syscall(SYS_io_uring_enter, ring, 2, 0, 0, NULL, 0) == 2);
    expect_pair(13, -ECANCELED, 10, -ETIME);
    ts[0] = 60;
    enqueue(recv);
    enqueue(timer);
    CHECK(syscall(SYS_io_uring_enter, ring, 2, 0, 0, NULL, 0) == 2);
    submit((struct sqe){ .op = 12, .fd = -1, .addr = 10, .tag = 15,
                         .op_flags = 16, .off = (uintptr_t)soon });
    struct cqe updated = completion();
    CHECK(updated.tag == 15 && updated.res == 0);
    expect_pair(13, -ECANCELED, 10, -ETIME);
    CHECK(send(fd[1], "Z", 1, 0) == 1);
    enqueue(recv);
    enqueue(timer);
    CHECK(syscall(SYS_io_uring_enter, ring, 2, 0, 0, NULL, 0) == 2);
    expect_pair(13, 1, 10, -ECANCELED);
    CHECK(byte == 'Z');
    CHECK(close(fd[0]) == 0 && close(fd[1]) == 0);
}

static void multishot_accept(void)
{
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in addr = {
        .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)
    };
    socklen_t len = sizeof(addr);
    CHECK(listener >= 0 && bind(listener, (struct sockaddr *)&addr, len) == 0);
    CHECK(listen(listener, 4) == 0);
    CHECK(getsockname(listener, (struct sockaddr *)&addr, &len) == 0);
    submit((struct sqe){ .op = 13, .fd = listener, .priority = 1, .tag = 20 });
    for (int i = 0; i < 2; ++i) {
        int client = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(client >= 0);
        struct cqe accepted;
        if (i == 0) {
            CHECK(connect(client, (struct sockaddr *)&addr, len) == 0);
            accepted = completion();
        } else {
            submit((struct sqe){ .op = CONNECT, .fd = client, .addr = (uintptr_t)&addr,
                                 .off = len, .tag = 24 });
            struct cqe a = completion(), b = completion();
            struct cqe connected = a.tag == 24 ? a : b;
            accepted = a.tag == 24 ? b : a;
            CHECK(connected.tag == 24 && connected.res == 0 && connected.flags == 0);
        }
        CHECK(accepted.tag == 20 && accepted.res >= 0 && (accepted.flags & MORE));
        char first[2] = {0}, second[3] = {0};
        struct iovec vectors[] = {{first, sizeof(first)}, {NULL, 0}, {second, sizeof(second)}};
        struct msghdr msg = { .msg_iov = vectors, .msg_iovlen = 3 };
        CHECK(send(client, "ABC", 3, 0) == 3);
        submit((struct sqe){ .op = RECVMSG, .fd = accepted.res, .addr = (uintptr_t)&msg,
                             .len = 1, .op_flags = MSG_WAITALL, .tag = 23 });
        CHECK(LOAD(WORD(cq, params.cq.head)) == LOAD(WORD(cq, params.cq.tail)));
        CHECK(send(client, "DE", 2, 0) == 2);
        struct cqe full = completion();
        CHECK(full.tag == 23 && full.res == 5);
        CHECK(!memcmp(first, "AB", 2) && !memcmp(second, "CDE", 3));
        struct iovec out[] = {{"X", 1}, {"Y", 1}};
        struct msghdr outgoing = { .msg_iov = out, .msg_iovlen = 2 };
        submit((struct sqe){ .op = SENDMSG, .fd = client, .addr = (uintptr_t)&outgoing,
                             .len = 1, .tag = 25 });
        struct cqe sent = completion();
        CHECK(sent.tag == 25 && sent.res == 2 && sent.flags == 0);
        char data[4] = {0};
        submit((struct sqe){ .op = RECV, .fd = accepted.res, .addr = (uintptr_t)data,
                             .len = 4, .op_flags = MSG_WAITALL, .tag = 21 });
        CHECK(shutdown(client, SHUT_WR) == 0);
        struct cqe partial = completion();
        CHECK(partial.tag == 21 && partial.res == 2 && !memcmp(data, "XY", 2));
        CHECK(close(client) == 0 && close(accepted.res) == 0);
    }
    submit((struct sqe){ .op = CANCEL, .fd = listener, .op_flags = 2, .tag = 22 });
    expect_pair(20, -ECANCELED, 22, 0);
    CHECK(close(listener) == 0);
}

static void remap_group(void)
{
    struct registration reg = { .entries = 2, .group = 42, .flags = 1 };
    struct registration unreg = { .group = 42 };
    off_t offset = 0x80000000ULL | (42ULL << 16);
    CHECK(syscall(SYS_io_uring_register, ring, 22, &reg, 1) == 0);
    struct buffer *old = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, ring, offset);
    CHECK(old != MAP_FAILED);
    CHECK(syscall(SYS_io_uring_register, ring, 22, &reg, 1) == -1 && errno == EEXIST);
    CHECK(syscall(SYS_io_uring_register, ring, 23, &unreg, 1) == 0);
    CHECK(syscall(SYS_io_uring_register, ring, 22, &reg, 1) == 0);
    struct buffer *fresh = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, ring, offset);
    CHECK(fresh != MAP_FAILED);
    STORE(&old->tail, 1);
    CHECK(LOAD(&fresh->tail) == 0);
    int fd[2];
    pair(fd);
    char byte = 0;
    *fresh = (struct buffer){ .addr = (uintptr_t)&byte, .len = 1, .id = 33 };
    STORE(&fresh->tail, 1);
    CHECK(send(fd[1], "M", 1, 0) == 1);
    submit((struct sqe){ .op = RECV, .fd = fd[0], .flags = SELECT_BUFFER, .group = 42, .tag = 53 });
    struct cqe event = completion();
    CHECK(event.tag == 53 && event.res == 1 && byte == 'M');
    CHECK((event.flags & BUFFER) && (event.flags >> 16) == 33);
    CHECK(syscall(SYS_io_uring_register, ring, 23, &unreg, 1) == 0);
    CHECK(munmap(old, 4096) == 0 && munmap(fresh, 4096) == 0);
    CHECK(close(fd[0]) == 0 && close(fd[1]) == 0);
}

// Keep the CQ full until both the short read and EOF are ready. No second
// notification will arrive after the receiver consumes the data.
static void waitall_eof(void)
{
    char data[4] = {0};
    int fd[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fd) == 0);
    submit((struct sqe){ .op = RECV, .fd = fd[0], .addr = (uintptr_t)data,
                         .len = sizeof(data), .op_flags = MSG_WAITALL, .tag = 60 });
    for (unsigned i = 0; i < params.cq_entries; i++)
        submit((struct sqe){ .tag = 200 + i });
    CHECK(send(fd[1], "XY", 2, 0) == 2 && shutdown(fd[1], SHUT_WR) == 0);
    uint32_t *head = WORD(cq, params.cq.head);
    uint32_t pos = LOAD(head);
    CHECK(LOAD(WORD(cq, params.cq.tail)) - pos == params.cq_entries);
    struct cqe *events = (struct cqe *)(cq + params.cq.cqes);
    for (unsigned i = 0; i < params.cq_entries; i++) {
        struct cqe event = events[(pos + i) & *WORD(cq, params.cq.mask)];
        CHECK(event.tag == 200 + i && event.res == 0);
    }
    STORE(head, pos + params.cq_entries);
    struct cqe event = completion();
    CHECK(event.tag == 60 && event.res == 2 && !memcmp(data, "XY", 2));
    CHECK(close(fd[0]) == 0 && close(fd[1]) == 0);
}

static void overflow(void)
{
    int64_t ts[2] = {60, 0};
    submit((struct sqe){ .op = 11, .fd = -1, .addr = (uintptr_t)ts, .len = 1, .tag = 54 });
    for (unsigned i = 0; i <= params.cq_entries; ++i)
        submit((struct sqe){ .tag = 100 + i });
    CHECK(LOAD(WORD(sq, params.sq.word4)) & 2);
    submit((struct sqe){ .op = CANCEL, .fd = -1, .addr = 54, .tag = 55 });
    for (unsigned i = 0; i < params.cq_entries; ++i) {
        struct cqe event = completion();
        CHECK(event.tag == 100 + i && event.res == 0);
    }
    CHECK(syscall(SYS_io_uring_enter, ring, 0, 0, 1, NULL, 0) == 0);
    struct cqe last = completion();
    CHECK(last.tag == 100 + params.cq_entries && last.res == 0);
    expect_pair(54, -ECANCELED, 55, 0);
    CHECK(!(LOAD(WORD(sq, params.sq.word4)) & 2));
    CHECK(LOAD(WORD(cq, params.cq.word4)) == 0);
    CHECK(LOAD(WORD(cq, params.cq.head)) == LOAD(WORD(cq, params.cq.tail)));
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
    waitall_eof();
    provided_buffers();
    registered_ring();
    timeouts();
    multishot_accept();
    remap_group();
    overflow();
    CHECK(munmap(sq, sq_bytes) == 0 && munmap(cq, cq_bytes) == 0);
    CHECK(munmap(sqes, entries_bytes) == 0 && close(ring) == 0);
    puts("uring-network PASS");
    return 0;
}
