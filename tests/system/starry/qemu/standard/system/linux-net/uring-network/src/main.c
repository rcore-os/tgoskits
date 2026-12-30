#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <sys/wait.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>
#include <time.h>

#define CHECK(x) do { if (!(x)) { \
    fprintf(stderr, "uring-network FAIL line %d: %s errno=%d\n", __LINE__, #x, errno); \
    exit(1); \
} } while (0)

#ifndef SYS_io_uring_setup
#define SYS_io_uring_setup 425
#define SYS_io_uring_enter 426
#define SYS_io_uring_register 427
#endif
#ifndef SYS_epoll_pwait2
// Linux assigns 441 on x86-64 and all three asm-generic targets.
#define SYS_epoll_pwait2 441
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
       SELECT_BUFFER = 32, MULTISHOT = 2, BUFFER = 1, MORE = 2,
       TIMEOUT_UPDATE = 2, TIMEOUT_BOOTTIME = 4, LINK_TIMEOUT_UPDATE = 16,
       CQ_OVERFLOW = 2, GETEVENTS = 1 };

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

static int64_t monotonic_ms(void)
{
    struct timespec ts;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &ts) == 0);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

/* Poll before entering the ring again. A parked operation must wake its ring. */
#define completion() completion_at(__LINE__)
static struct cqe completion_at(unsigned line)
{
    struct pollfd pfd = { .fd = ring, .events = POLLIN };
    int64_t deadline = monotonic_ms() + 5000;
    int polled;
    do {
        int ms = (int)(deadline - monotonic_ms());
        CHECK(ms > 0);
        polled = poll(&pfd, 1, ms);
    } while (polled < 0 && errno == EINTR);
    if (polled != 1 || !(pfd.revents & POLLIN))
        fprintf(stderr, "CQ wait at line %u returned %d, revents=%#x, head=%u tail=%u\n",
                line, polled, pfd.revents, LOAD(WORD(cq, params.cq.head)), LOAD(WORD(cq, params.cq.tail)));
    CHECK(polled == 1 && (pfd.revents & POLLIN));
    uint32_t *head = WORD(cq, params.cq.head);
    uint32_t pos = LOAD(head);
    /* Linux may report an overflow ready before copying deferred CQEs. */
    if (pos == LOAD(WORD(cq, params.cq.tail))) {
        CHECK(LOAD(WORD(sq, params.sq.word4)) & CQ_OVERFLOW);
        CHECK(syscall(SYS_io_uring_enter, ring, 0, 0, GETEVENTS, NULL, 0) == 0);
        CHECK(pos != LOAD(WORD(cq, params.cq.tail)));
    }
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

static void empty_recvmsg(int fd)
{
    uint32_t header[8];
    memset(header, 0xff, sizeof(header));
    struct msghdr msg = {0};
    submit((struct sqe){ .op = PROVIDE, .fd = 1, .addr = (uintptr_t)header,
                         .off = 80, .len = sizeof(header), .group = 12, .tag = 81 });
    struct cqe event = completion();
    CHECK(event.tag == 81 && event.res == 0);
    submit((struct sqe){ .op = RECVMSG, .fd = fd, .flags = SELECT_BUFFER,
                         .priority = MULTISHOT, .group = 12, .tag = 82,
                         .addr = (uintptr_t)&msg, .len = 1 });
    event = completion();
    CHECK(event.tag == 82 && event.res == 16);
    CHECK((event.flags & (BUFFER | MORE)) == BUFFER && event.flags >> 16 == 80);
    CHECK(header[0] == 0 && header[1] == 0 && header[2] == 0);
}

static void provided_buffers(void)
{
    int fd[2];
    pair(fd);
    CHECK(send(fd[1], "", 0, 0) == 0);
    empty_recvmsg(fd[0]);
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
    /* A zero-length datagram ends RECV and recycles its buffer. */
    CHECK(send(fd[1], "", 0, 0) == 0);
    submit((struct sqe){ .op = RECV, .fd = fd[0], .flags = SELECT_BUFFER,
                         .priority = MULTISHOT, .group = 7, .tag = 83 });
    event = completion();
    CHECK(event.tag == 83 && event.res == 0 && !(event.flags & (BUFFER | MORE)));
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
    // Keep the child mapping live while the parent first writes the pin.
    int gate[2];
    CHECK(pipe(gate) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        char byte;
        close(gate[1]);
        CHECK(read(gate[0], &byte, 1) == 1 && LOAD(&descs[0].tail) == 0);
        _exit(0);
    }
    CHECK(close(gate[0]) == 0);
    unsigned char storage[2][128] = {{0}};
    for (unsigned i = 0; i < 2; ++i)
        descs[i] = (struct buffer){ .addr = (uintptr_t)storage[i], .len = 128, .id = 60 + i };
    STORE(&descs[0].tail, 2);
    CHECK(write(gate[1], "x", 1) == 1 && close(gate[1]) == 0);
    int result;
    CHECK(waitpid(child, &result, 0) == child && WIFEXITED(result) && WEXITSTATUS(result) == 0);
    /* Registration must keep the published pages after VA replacement. */
    CHECK(mmap(descs, 4096, PROT_READ | PROT_WRITE, MAP_FIXED | MAP_PRIVATE |
               MAP_ANONYMOUS, -1, 0) == descs);
    CHECK(LOAD(&descs[0].tail) == 0);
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
    struct sqe update = { .op = 12, .fd = -1, .addr = 10, .tag = 14,
                          .op_flags = TIMEOUT_UPDATE | TIMEOUT_BOOTTIME,
                          .off = (uintptr_t)soon };
    // A timeout update must keep the clock selected by the original request.
    submit(update);
    event = completion();
    CHECK(event.tag == 14 && event.res == -EINVAL);
    update.op_flags = TIMEOUT_UPDATE;
    submit(update);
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
    // The link selector alone still removes only a standalone timeout.
    update.tag = 15;
    update.op_flags = LINK_TIMEOUT_UPDATE;
    submit(update);
    event = completion();
    CHECK(event.tag == 15 && event.res == -ENOENT);
    update.op_flags = TIMEOUT_UPDATE | LINK_TIMEOUT_UPDATE;
    submit(update);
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

static struct cqe overflow_shot(struct sqe shot)
{
    for (unsigned i = 0; i < params.cq_entries; ++i)
        submit((struct sqe){ .tag = 200 + i });
    submit(shot);
    CHECK(LOAD(WORD(sq, params.sq.word4)) & CQ_OVERFLOW);
    for (unsigned i = 0; i < params.cq_entries; ++i) {
        struct cqe event = completion();
        CHECK(event.tag == 200 + i && event.res == 0);
    }
    CHECK(syscall(SYS_io_uring_enter, ring, 0, 0, GETEVENTS, NULL, 0) == 0);
    struct cqe last = completion();
    CHECK(last.tag == shot.tag && !(last.flags & MORE));
    CHECK(!(LOAD(WORD(sq, params.sq.word4)) & CQ_OVERFLOW));
    CHECK(LOAD(WORD(cq, params.cq.head)) == LOAD(WORD(cq, params.cq.tail)));
    return last;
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
        empty_recvmsg(accepted.res);
        CHECK(close(client) == 0 && close(accepted.res) == 0);
    }
    submit((struct sqe){ .op = CANCEL, .fd = listener, .op_flags = 2, .tag = 22 });
    expect_pair(20, -ECANCELED, 22, 0);
    int client = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(client >= 0 && connect(client, (struct sockaddr *)&addr, len) == 0);
    struct pollfd ready = { .fd = listener, .events = POLLIN };
    CHECK(poll(&ready, 1, 5000) == 1 && (ready.revents & POLLIN));
    struct cqe final = overflow_shot((struct sqe){
        .op = 13, .fd = listener, .priority = 1, .tag = 84 });
    CHECK(final.res >= 0 && send(client, "Q", 1, 0) == 1);
    char byte;
    CHECK(recv(final.res, &byte, 1, 0) == 1 && byte == 'Q');
    CHECK(close(client) == 0 && close(final.res) == 0);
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
    int fd[2];
    pair(fd);
    char byte = 0;
    submit((struct sqe){ .op = PROVIDE, .fd = 1, .addr = (uintptr_t)&byte,
                         .off = 85, .len = 1, .group = 13, .tag = 86 });
    struct cqe provided = completion();
    CHECK(provided.tag == 86 && provided.res == 0);
    CHECK(send(fd[1], "R", 1, 0) == 1);
    struct cqe final = overflow_shot((struct sqe){
        .op = RECV, .fd = fd[0], .flags = SELECT_BUFFER,
        .priority = MULTISHOT, .group = 13, .tag = 87 });
    CHECK(final.res == 1 && (final.flags & BUFFER) && final.flags >> 16 == 85);
    CHECK(byte == 'R');
    CHECK(close(fd[0]) == 0 && close(fd[1]) == 0);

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

static void fixed_cancel(void)
{
    int fd[2];
    pair(fd);
    char byte;
    int files[] = {fd[0], -1};
    CHECK(syscall(SYS_io_uring_register, ring, 2, files, 2) == 0);
    CHECK(close(fd[0]) == 0);
    submit((struct sqe){ .op = RECV, .flags = 1, .fd = 0, .addr = (uintptr_t)&byte,
                         .len = 1, .tag = 310 });
    submit((struct sqe){ .op = CANCEL, .fd = 1, .op_flags = 2 | 8, .tag = 311 });
    struct cqe event = completion();
    CHECK(event.tag == 311 && event.res == -EBADF);
    submit((struct sqe){ .op = CANCEL, .fd = 0, .op_flags = 2 | 8, .tag = 312 });
    expect_pair(310, -ECANCELED, 312, 0);
    CHECK(syscall(SYS_io_uring_register, ring, 3, NULL, 0) == 0);
    CHECK(close(fd[1]) == 0);
}

static void clock_timeouts(void)
{
    struct timespec ts;
    CHECK(clock_gettime(CLOCK_REALTIME, &ts) == 0);
    struct sqe timer = { .op = 11, .fd = -1, .addr = (uintptr_t)&ts, .len = 1,
                         .op_flags = 1 | 8, .tag = 320 };
    submit(timer);
    struct cqe event = completion();
    CHECK(event.tag == 320 && event.res == -ETIME && !event.flags);
    timer.op_flags = 64 | 1;
    submit(timer);
    CHECK(completion().res == -EINVAL);
    timer.op_flags = 64 | 8;
    timer.off = 3;
    ts = (struct timespec){ .tv_nsec = 1000000 };
    submit(timer);
    for (int i = 0; i < 3; i++) {
        event = completion();
        CHECK(event.tag == 320 && event.res == -ETIME && event.flags == (i < 2 ? MORE : 0));
    }
}

static void waitall_rights(void)
{
    int fd[2], received;
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fd) == 0);
    char bytes[4] = {0};
    struct iovec out = { .iov_base = "A", .iov_len = 1 };
    struct iovec in = { .iov_base = bytes, .iov_len = sizeof(bytes) };
    union { struct cmsghdr align; char data[CMSG_SPACE(sizeof(int))]; } control = {0}, reply = {0};
    struct msghdr tx = { .msg_iov = &out, .msg_iovlen = 1,
                         .msg_control = control.data, .msg_controllen = sizeof(control.data) };
    struct msghdr rx = { .msg_iov = &in, .msg_iovlen = 1,
                         .msg_control = reply.data, .msg_controllen = sizeof(reply.data) };
    struct cmsghdr *hdr = CMSG_FIRSTHDR(&tx);
    hdr->cmsg_level = SOL_SOCKET;
    hdr->cmsg_type = SCM_RIGHTS;
    hdr->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(hdr), &fd[1], sizeof(int));
    submit((struct sqe){ .op = RECVMSG, .fd = fd[0], .addr = (uintptr_t)&rx,
                         .len = 1, .op_flags = MSG_WAITALL, .tag = 330 });
    CHECK(sendmsg(fd[1], &tx, 0) == 1);
    struct cqe event = completion();
    CHECK(event.tag == 330 && event.res == 1 && bytes[0] == 'A' && !(rx.msg_flags & MSG_CTRUNC));
    hdr = CMSG_FIRSTHDR(&rx);
    CHECK(hdr && hdr->cmsg_level == SOL_SOCKET && hdr->cmsg_type == SCM_RIGHTS &&
          hdr->cmsg_len == CMSG_LEN(sizeof(int)));
    memcpy(&received, CMSG_DATA(hdr), sizeof(int));
    CHECK(close(fd[1]) == 0 && send(received, "B", 1, 0) == 1);
    CHECK(read(fd[0], bytes, 1) == 1 && bytes[0] == 'B');
    CHECK(close(received) == 0 && close(fd[0]) == 0);
}

/* Wait for the caller to enter its blocking syscall. The pipe keeps the
 * sender alive until completion, so SIGCHLD cannot wake the waiter. */
static void send_when_sleeping(pid_t waiter, int sender, int ack)
{
    char path[64], buf[512];
    snprintf(path, sizeof(path), "/proc/%ld/stat", (long)waiter);
    struct timespec start, now;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &start) == 0);
    for (;;) {
        int stat = open(path, O_RDONLY);
        CHECK(stat >= 0);
        ssize_t n = read(stat, buf, sizeof(buf) - 1);
        CHECK(n > 0 && close(stat) == 0);
        buf[n] = 0;
        char *end = strrchr(buf, ')');
        CHECK(end && end + 2 < buf + n);
        if (end[2] == 'S')
            break;
        CHECK(clock_gettime(CLOCK_MONOTONIC, &now) == 0 && now.tv_sec - start.tv_sec < 5);
        sched_yield();
    }
    CHECK(send(sender, "Q", 1, 0) == 1);
    CHECK(read(ack, buf, 1) == 1);
    _exit(0);
}

/* Linux may interrupt a wait to run io_uring task work before returning to
 * userspace. Rebuild all in/out arguments, but never restart the timeout. */
static void wait_ready(long nr, int ep)
{
    int64_t deadline = monotonic_ms() + 5000;
    CHECK(ring < FD_SETSIZE);
    for (;;) {
        int ms = (int)(deadline - monotonic_ms());
        CHECK(ms > 0);
        struct timespec ts = { .tv_sec = ms / 1000, .tv_nsec = (ms % 1000) * 1000000 };
        struct epoll_event ev = {0};
        struct pollfd pfd = { .fd = ring, .events = POLLIN };
        fd_set set;
        FD_ZERO(&set);
        FD_SET(ring, &set);
        long ready;
        switch (nr) {
#ifdef SYS_poll
        case SYS_poll:
            ready = syscall(SYS_poll, &pfd, 1, ms);
            break;
#endif
        case SYS_ppoll:
            ready = syscall(SYS_ppoll, &pfd, 1, &ts, NULL, 8);
            break;
#ifdef SYS_select
        case SYS_select: {
            struct timeval tv = { .tv_sec = ms / 1000, .tv_usec = (ms % 1000) * 1000 };
            ready = syscall(SYS_select, ring + 1, &set, NULL, NULL, &tv);
            break;
        }
#endif
        case SYS_pselect6:
            ready = syscall(SYS_pselect6, ring + 1, &set, NULL, NULL, &ts, NULL);
            break;
#ifdef SYS_epoll_wait
        case SYS_epoll_wait:
            ready = syscall(SYS_epoll_wait, ep, &ev, 1, ms);
            break;
#endif
        case SYS_epoll_pwait:
            ready = syscall(SYS_epoll_pwait, ep, &ev, 1, ms, NULL, 8);
            break;
        case SYS_epoll_pwait2:
            ready = syscall(SYS_epoll_pwait2, ep, &ev, 1, &ts, NULL, 8);
            break;
        default:
            CHECK(0);
        }
        if (ready < 0 && errno == EINTR)
            continue;
        CHECK(ready == 1);
        switch (nr) {
#ifdef SYS_poll
        case SYS_poll:
#endif
        case SYS_ppoll:
            CHECK(pfd.revents & POLLIN);
            return;
#ifdef SYS_select
        case SYS_select:
#endif
        case SYS_pselect6:
            CHECK(FD_ISSET(ring, &set));
            return;
        default:
            CHECK(ev.data.fd == ring && (ev.events & EPOLLIN));
            return;
        }
    }
}

/* Use the raw ABI: libc may implement several of these via one syscall. */
static void wait_network_cq(long nr)
{
    int fd[2];
    pair(fd);
    int ep = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event ev = { .events = EPOLLIN, .data.fd = ring };
    CHECK(ep >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, ring, &ev) == 0);
    char byte = 0;
    submit((struct sqe){ .op = RECV, .fd = fd[0], .addr = (uintptr_t)&byte,
                         .len = 1, .tag = 400 + nr });
    CHECK(LOAD(WORD(cq, params.cq.head)) == LOAD(WORD(cq, params.cq.tail)));
    int ack[2];
    CHECK(pipe(ack) == 0);
    pid_t waiter = getpid();
    pid_t sender = fork();
    CHECK(sender >= 0);
    if (sender == 0) {
        CHECK(close(ack[1]) == 0);
        send_when_sleeping(waiter, fd[1], ack[0]);
    }
    CHECK(close(ack[0]) == 0);
    wait_ready(nr, ep);
    CHECK(LOAD(WORD(cq, params.cq.head)) != LOAD(WORD(cq, params.cq.tail)));
    struct cqe event = completion();
    CHECK(event.tag == (uint64_t)(400 + nr) && event.res == 1 && byte == 'Q');
    CHECK(write(ack[1], "A", 1) == 1 && close(ack[1]) == 0);
    int status;
    CHECK(waitpid(sender, &status, 0) == sender && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(close(ep) == 0 && close(fd[0]) == 0 && close(fd[1]) == 0);
    printf("uring-network wait syscall %ld PASS\n", nr);
}

/* Each phase shares the same ring. Name the active contract before a wait
 * so a guest timeout identifies the outstanding operation. */
#define RUN_PHASE(name) do { puts("uring-network " #name); fflush(stdout); name(); } while (0)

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
#ifdef SYS_poll
    wait_network_cq(SYS_poll);
#endif
    wait_network_cq(SYS_ppoll);
#ifdef SYS_select
    wait_network_cq(SYS_select);
#endif
    wait_network_cq(SYS_pselect6);
#ifdef SYS_epoll_wait
    wait_network_cq(SYS_epoll_wait);
#endif
    wait_network_cq(SYS_epoll_pwait);
    wait_network_cq(SYS_epoll_pwait2);
    RUN_PHASE(waitall_eof);
    RUN_PHASE(waitall_rights);
    RUN_PHASE(fixed_cancel);
    RUN_PHASE(clock_timeouts);
    RUN_PHASE(provided_buffers);
    RUN_PHASE(registered_ring);
    RUN_PHASE(timeouts);
    RUN_PHASE(multishot_accept);
    RUN_PHASE(remap_group);
    RUN_PHASE(overflow);
    CHECK(munmap(sq, sq_bytes) == 0 && munmap(cq, cq_bytes) == 0);
    CHECK(munmap(sqes, entries_bytes) == 0 && close(ring) == 0);
    puts("uring-network PASS");
    return 0;
}
