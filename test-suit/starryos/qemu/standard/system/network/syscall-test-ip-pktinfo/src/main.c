#define _GNU_SOURCE
#include "test_framework.h"
#include <netinet/in.h>
#include <arpa/inet.h>
#include <net/if.h>
#include <poll.h>
#include <limits.h>
#include <stdint.h>
#include <time.h>
#include <sys/syscall.h>
#include <sys/socket.h>
#include <unistd.h>
#include <errno.h>

/* IPv4 packet-info must report real per-datagram addresses and support replies.
 * IPV6_RECVPKTINFO retains its existing acceptance checks; native IPv6 packet
 * delivery is outside this case. IPV6_PKTINFO requires struct in6_pktinfo, so
 * the former int-sized success expectation was not a Linux contract.
 */

#ifndef IP_PKTINFO
#define IP_PKTINFO 8
#endif
#ifndef IPV6_RECVPKTINFO
#define IPV6_RECVPKTINFO 49
#endif
#ifndef IPV6_PKTINFO
#define IPV6_PKTINFO 50
#endif


/* A failed operation aborts this contract with the exact expression and errno.
 * poll only bounds failure; a readable descriptor releases every receive.
 */
#define REQUIRE(expr) do { \
    if (!(expr)) { \
        printf("IPv4 packet-info contract: line %d: %s (errno=%d)\n", \
               __LINE__, #expr, errno); \
        goto out; \
    } \
} while (0)

enum control_mode { CONTROL_FULL, CONTROL_TRUNCATED, CONTROL_DISABLED };

static int read_packet(int fd, int flags, char expected, const char *destination,
                       unsigned int ifindex, enum control_mode mode)
{
    struct pollfd ready = { .fd = fd, .events = POLLIN };
    union { struct cmsghdr align; unsigned char bytes[CMSG_SPACE(sizeof(struct in_pktinfo))]; } control;
    struct sockaddr_in peer = { 0 };
    char payload = 0;
    struct iovec iov = { .iov_base = &payload, .iov_len = sizeof(payload) };
    struct msghdr message = {
        .msg_name = &peer, .msg_namelen = sizeof(peer),
        .msg_iov = &iov, .msg_iovlen = 1,
        .msg_control = control.bytes,
        .msg_controllen = mode == CONTROL_TRUNCATED ? CMSG_LEN(0) : sizeof(control.bytes),
    };
    int result = -1;
    memset(&control, 0, sizeof(control));
    REQUIRE(poll(&ready, 1, 3000) == 1 && (ready.revents & POLLIN));
    REQUIRE(syscall(SYS_recvmsg, fd, &message, flags) == (expected == 0 ? 0 : 1));
    REQUIRE(payload == expected && peer.sin_family == AF_INET
            && peer.sin_addr.s_addr == htonl(INADDR_LOOPBACK));
    if (mode == CONTROL_DISABLED) {
        REQUIRE(message.msg_controllen == 0 && !(message.msg_flags & MSG_CTRUNC));
    } else if (mode == CONTROL_TRUNCATED) {
        REQUIRE(message.msg_flags & MSG_CTRUNC);
    } else {
        struct cmsghdr *header = CMSG_FIRSTHDR(&message);
        struct in_pktinfo info;
        struct in_addr wanted;
        REQUIRE(!(message.msg_flags & MSG_CTRUNC));
        REQUIRE(header && header->cmsg_level == IPPROTO_IP
                && header->cmsg_type == IP_PKTINFO
                && header->cmsg_len == CMSG_LEN(sizeof(info)));
        memcpy(&info, CMSG_DATA(header), sizeof(info));
        REQUIRE(inet_pton(AF_INET, destination, &wanted) == 1);
        REQUIRE(info.ipi_ifindex == (int)ifindex
                && info.ipi_spec_dst.s_addr == (ifindex == 0 ? htonl(INADDR_ANY) : wanted.s_addr)
                && info.ipi_addr.s_addr == wanted.s_addr);
        REQUIRE(message.msg_controllen == CMSG_SPACE(sizeof(info)));
    }
    result = 0;
out:
    return result;
}

#define QUEUE_REQUIRE(expression) do { \
    if (!(expression)) { \
        fprintf(stderr, "pktinfo queue: line %d: %s errno=%d\n", \
                __LINE__, #expression, errno); \
        goto out; \
    } \
} while (0)

struct queue_payload {
    uint32_t sequence;
    unsigned char pattern[1020];
};
_Static_assert(sizeof(struct queue_payload) == 1024, "ordinary 1KiB datagrams");

static int queue_readable(int fd)
{
    struct pollfd ready = { .fd = fd, .events = POLLIN };
    struct timespec timeout = { .tv_sec = 3 };
    return syscall(SYS_ppoll, &ready, 1, &timeout, NULL, 0) == 1 && (ready.revents & POLLIN);
}

static int queue_send(int sender, struct sockaddr_in destination, uint32_t sequence)
{
    struct queue_payload payload;
    payload.sequence = sequence;
    memset(payload.pattern, (int)(sequence % 251), sizeof(payload.pattern));
    if (inet_pton(AF_INET, (sequence & 1) ? "127.0.0.53" : "127.0.0.1",
                  &destination.sin_addr) != 1)
        return -1;
    return syscall(SYS_sendto, sender, &payload, sizeof(payload), 0,
                   &destination, sizeof(destination)) == sizeof(payload) ? 0 : -1;
}

/* 0: one verified datagram, 1: actual EAGAIN, -1: invalid data or control. */
static int queue_receive(int fd, in_port_t sender_port, unsigned int lo,
                         uint32_t *sequence)
{
    struct queue_payload payload;
    struct sockaddr_in peer = {0};
    union {
        struct cmsghdr align;
        unsigned char bytes[CMSG_SPACE(sizeof(struct in_pktinfo))];
    } control = {0};
    struct iovec vector = { .iov_base = &payload, .iov_len = sizeof(payload) };
    struct msghdr message = {
        .msg_name = &peer, .msg_namelen = sizeof(peer),
        .msg_iov = &vector, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes),
    };
    ssize_t received = syscall(SYS_recvmsg, fd, &message, MSG_DONTWAIT);
    if (received < 0 && (errno == EAGAIN || errno == EWOULDBLOCK))
        return 1;
    if (received != sizeof(payload) || peer.sin_family != AF_INET ||
        peer.sin_addr.s_addr != htonl(INADDR_LOOPBACK) || peer.sin_port != sender_port ||
        (message.msg_flags & (MSG_TRUNC | MSG_CTRUNC)) ||
        message.msg_controllen != CMSG_SPACE(sizeof(struct in_pktinfo)))
        return -1;
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    if (!header || header->cmsg_level != IPPROTO_IP || header->cmsg_type != IP_PKTINFO ||
        header->cmsg_len != CMSG_LEN(sizeof(struct in_pktinfo)))
        return -1;
    struct in_pktinfo info;
    memcpy(&info, CMSG_DATA(header), sizeof(info));
    struct in_addr wanted;
    if (inet_pton(AF_INET, (payload.sequence & 1) ? "127.0.0.53" : "127.0.0.1",
                  &wanted) != 1 || info.ipi_ifindex != (int)lo ||
        info.ipi_addr.s_addr != wanted.s_addr || info.ipi_spec_dst.s_addr != wanted.s_addr)
        return -1;
    for (size_t i = 0; i < sizeof(payload.pattern); ++i)
        if (payload.pattern[i] != payload.sequence % 251)
            return -1;
    *sequence = payload.sequence;
    return 0;
}

static int ipv4_packet_info_queue_lifecycle(void)
{
    int receiver = -1, sender = -1, control = -1, result = -1;
    int one = 1, requested = 64 * 1024, actual = 0;
    unsigned int lo = if_nametoindex("lo");
    struct sockaddr_in data_address = { .sin_family = AF_INET };
    struct sockaddr_in sender_address = {
        .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    struct sockaddr_in control_address = sender_address;
    socklen_t length;
    QUEUE_REQUIRE(lo != 0);
    receiver = (int)syscall(SYS_socket, AF_INET, SOCK_DGRAM, 0);
    sender = (int)syscall(SYS_socket, AF_INET, SOCK_DGRAM, 0);
    control = (int)syscall(SYS_socket, AF_INET, SOCK_DGRAM, 0);
    QUEUE_REQUIRE(receiver >= 0 && sender >= 0 && control >= 0);
    QUEUE_REQUIRE(syscall(SYS_setsockopt, receiver, SOL_SOCKET, SO_RCVBUF,
                          &requested, sizeof(requested)) == 0);
    length = sizeof(actual);
    QUEUE_REQUIRE(syscall(SYS_getsockopt, receiver, SOL_SOCKET, SO_RCVBUF,
                          &actual, &length) == 0 && length == sizeof(actual));
    QUEUE_REQUIRE(actual >= 1024 && actual <= 1024 * 1024);
    QUEUE_REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO,
                          &one, sizeof(one)) == 0);
    QUEUE_REQUIRE(syscall(SYS_bind, receiver, &data_address, sizeof(data_address)) == 0);
    length = sizeof(data_address);
    QUEUE_REQUIRE(syscall(SYS_getsockname, receiver, &data_address, &length) == 0);
    QUEUE_REQUIRE(syscall(SYS_bind, sender, &sender_address, sizeof(sender_address)) == 0);
    length = sizeof(sender_address);
    QUEUE_REQUIRE(syscall(SYS_getsockname, sender, &sender_address, &length) == 0);
    QUEUE_REQUIRE(syscall(SYS_bind, control, &control_address, sizeof(control_address)) == 0);
    length = sizeof(control_address);
    QUEUE_REQUIRE(syscall(SYS_getsockname, control, &control_address, &length) == 0);

    /* The amount is derived from the observed byte bound, not an internal
     * datagram-descriptor count. Linux accounts overhead and may retain fewer.
     */
    uint32_t attempts = (uint32_t)actual / (uint32_t)sizeof(struct queue_payload) + 16;
    for (uint32_t i = 0; i < attempts; ++i)
        QUEUE_REQUIRE(queue_send(sender, data_address, i) == 0);
    /* Same sender TX FIFO, followed by an independent control receive queue.
     * In Starry this marker passes the unique loopback protocol owner only
     * after all prior data packets have been admitted or discarded.
     */
    char marker = 'M', observed = 0;
    QUEUE_REQUIRE(syscall(SYS_sendto, sender, &marker, 1, 0,
                          &control_address, sizeof(control_address)) == 1);
    QUEUE_REQUIRE(queue_readable(control));
    struct sockaddr_in peer = {0};
    length = sizeof(peer);
    QUEUE_REQUIRE(syscall(SYS_recvfrom, control, &observed, 1, MSG_DONTWAIT,
                          &peer, &length) == 1 && observed == marker &&
                  peer.sin_port == sender_address.sin_port &&
                  peer.sin_addr.s_addr == sender_address.sin_addr.s_addr);

    uint32_t count = 0, sequence = 0;
    int drained = 0;
    for (uint32_t i = 0; i <= attempts; ++i) {
        int status = queue_receive(receiver, sender_address.sin_port, lo, &sequence);
        if (status == 1) { drained = 1; break; }
        QUEUE_REQUIRE(status == 0 && sequence == count);
        ++count;
    }
    QUEUE_REQUIRE(drained && count > 0 && count < attempts);

    /* Capacity is usable again; the metadata must belong to this new packet. */
    QUEUE_REQUIRE(queue_send(sender, data_address, attempts + 1) == 0);
    QUEUE_REQUIRE(queue_readable(receiver));
    QUEUE_REQUIRE(queue_receive(receiver, sender_address.sin_port, lo, &sequence) == 0 &&
                  sequence == attempts + 1);
    QUEUE_REQUIRE(queue_receive(receiver, sender_address.sin_port, lo, &sequence) == 1);

    /* Admit one old packet before closing, then bind a new socket to its port. */
    QUEUE_REQUIRE(queue_send(sender, data_address, attempts + 2) == 0);
    QUEUE_REQUIRE(queue_readable(receiver));
    QUEUE_REQUIRE(syscall(SYS_close, receiver) == 0);
    receiver = -1;
    receiver = (int)syscall(SYS_socket, AF_INET, SOCK_DGRAM, 0);
    QUEUE_REQUIRE(receiver >= 0);
    QUEUE_REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO,
                          &one, sizeof(one)) == 0);
    QUEUE_REQUIRE(syscall(SYS_bind, receiver, &data_address, sizeof(data_address)) == 0);
    QUEUE_REQUIRE(queue_receive(receiver, sender_address.sin_port, lo, &sequence) == 1);
    QUEUE_REQUIRE(queue_send(sender, data_address, attempts + 3) == 0);
    QUEUE_REQUIRE(queue_readable(receiver));
    QUEUE_REQUIRE(queue_receive(receiver, sender_address.sin_port, lo, &sequence) == 0 &&
                  sequence == attempts + 3);
    QUEUE_REQUIRE(queue_receive(receiver, sender_address.sin_port, lo, &sequence) == 1);
    result = 0;
out:
    if (receiver >= 0 && syscall(SYS_close, receiver) != 0) result = -1;
    if (sender >= 0 && syscall(SYS_close, sender) != 0) result = -1;
    if (control >= 0 && syscall(SYS_close, control) != 0) result = -1;
    return result;
}


static int ipv4_packet_info_contract(void)
{
    int receiver = -1, sender = -1, result = -1;
    int one = 1, value = -1;
    unsigned int lo = if_nametoindex("lo");
    struct sockaddr_in destination = { .sin_family = AF_INET };
    struct sockaddr_in client = { .sin_family = AF_INET };
    socklen_t length = sizeof(destination);
    REQUIRE(lo != 0);
    receiver = syscall(SYS_socket, AF_INET, SOCK_DGRAM, 0);
    sender = syscall(SYS_socket, AF_INET, SOCK_DGRAM, 0);
    REQUIRE(receiver >= 0 && sender >= 0);
    unsigned char tiny = 1;
    REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO, &tiny, 1) == 0);
    unsigned char small[4] = { 0xa5, 0xa5, 0xa5, 0xa5 };
    length = 3;
    REQUIRE(syscall(SYS_getsockopt, receiver, IPPROTO_IP, IP_PKTINFO, small, &length) == 0
            && length == 1 && small[0] == 1 && small[1] == 0xa5);
    REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO, NULL, 0) == 0);
    length = sizeof(value);
    REQUIRE(syscall(SYS_getsockopt, receiver, IPPROTO_IP, IP_PKTINFO, &value, &length) == 0 && value == 0);
    int wide[2] = { 1, 0 };
    REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO, wide, sizeof(wide)) == 0);
    REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO, &one, sizeof(one)) == 0);
    length = sizeof(value);
    REQUIRE(syscall(SYS_getsockopt, sender, IPPROTO_IP, IP_PKTINFO, &value, &length) == 0 && value == 0);
    REQUIRE(syscall(SYS_bind, receiver, &destination, sizeof(destination)) == 0);
    length = sizeof(destination);
    REQUIRE(syscall(SYS_getsockname, receiver, &destination, &length) == 0 && destination.sin_port != 0);
    client.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    REQUIRE(syscall(SYS_bind, sender, &client, sizeof(client)) == 0);
    length = sizeof(client);
    REQUIRE(syscall(SYS_getsockname, sender, &client, &length) == 0);

    REQUIRE(inet_pton(AF_INET, "127.0.0.1", &destination.sin_addr) == 1);
    REQUIRE(syscall(SYS_sendto, sender, "A", 1, 0, &destination, sizeof(destination)) == 1);
    REQUIRE(inet_pton(AF_INET, "127.0.0.53", &destination.sin_addr) == 1);
    REQUIRE(syscall(SYS_sendto, sender, "B", 1, 0, &destination, sizeof(destination)) == 1);
    REQUIRE(read_packet(receiver, MSG_PEEK, 'A', "127.0.0.1", lo, CONTROL_FULL) == 0);
    REQUIRE(read_packet(receiver, 0, 'A', "127.0.0.1", lo, CONTROL_TRUNCATED) == 0);
    REQUIRE(read_packet(receiver, 0, 'B', "127.0.0.53", lo, CONTROL_FULL) == 0);

    /* poll acknowledges actual arrival before changing the option. Linux
     * prepares ifindex/spec_dst at enqueue, then gates cmsg delivery at recv.
     */
    value = 0;
    REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO, &value, sizeof(value)) == 0);
    REQUIRE(syscall(SYS_sendto, sender, "C", 1, 0, &destination, sizeof(destination)) == 1);
    REQUIRE(read_packet(receiver, 0, 'C', "127.0.0.53", 0, CONTROL_DISABLED) == 0);
    REQUIRE(syscall(SYS_sendto, sender, "L", 1, 0, &destination, sizeof(destination)) == 1);
    struct pollfd arrived = { .fd = receiver, .events = POLLIN };
    REQUIRE(poll(&arrived, 1, 3000) == 1 && (arrived.revents & POLLIN));
    REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO, &one, sizeof(one)) == 0);
    REQUIRE(read_packet(receiver, 0, 'L', "127.0.0.53", 0, CONTROL_FULL) == 0);
    REQUIRE(syscall(SYS_sendto, sender, NULL, 0, 0, &destination, sizeof(destination)) == 0);
    REQUIRE(read_packet(receiver, MSG_PEEK, 0, "127.0.0.53", lo, CONTROL_FULL) == 0);
    REQUIRE(read_packet(receiver, 0, 0, "127.0.0.53", lo, CONTROL_FULL) == 0);

    union { struct cmsghdr align; unsigned char bytes[CMSG_SPACE(sizeof(struct in_pktinfo))]; } control;
    char reply = 'R';
    struct iovec iov = { .iov_base = &reply, .iov_len = 1 };
    struct msghdr message = {
        .msg_name = &client, .msg_namelen = sizeof(client),
        .msg_iov = &iov, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes),
    };
    memset(&control, 0, sizeof(control));
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    header->cmsg_level = IPPROTO_IP; header->cmsg_type = IP_PKTINFO;
    header->cmsg_len = CMSG_LEN(sizeof(struct in_pktinfo));
    struct in_pktinfo info = { 0 };
    REQUIRE(inet_pton(AF_INET, "127.0.0.53", &info.ipi_spec_dst) == 1);
    memcpy(CMSG_DATA(header), &info, sizeof(info));
    REQUIRE(syscall(SYS_sendmsg, receiver, &message, 0) == 1);
    struct pollfd ready = { .fd = sender, .events = POLLIN };
    REQUIRE(poll(&ready, 1, 3000) == 1 && (ready.revents & POLLIN));
    struct sockaddr_in from = { 0 };
    length = sizeof(from);
    REQUIRE(syscall(SYS_recvfrom, sender, &reply, 1, 0, &from, &length) == 1 && reply == 'R');
    REQUIRE(from.sin_addr.s_addr == info.ipi_spec_dst.s_addr);
    length = sizeof(destination);
    REQUIRE(syscall(SYS_getsockname, receiver, &destination, &length) == 0
            && destination.sin_addr.s_addr == htonl(INADDR_ANY));

    /* Explicit interface and source affect this message only. */
    info.ipi_ifindex = (int)lo;
    memcpy(CMSG_DATA(header), &info, sizeof(info));
    REQUIRE(syscall(SYS_sendmsg, receiver, &message, 0) == 1);
    REQUIRE(poll(&ready, 1, 3000) == 1 && (ready.revents & POLLIN));
    length = sizeof(from);
    REQUIRE(syscall(SYS_recvfrom, sender, &reply, 1, 0, &from, &length) == 1
            && from.sin_addr.s_addr == info.ipi_spec_dst.s_addr);
    REQUIRE(syscall(SYS_sendto, receiver, "D", 1, 0, &client, sizeof(client)) == 1);
    REQUIRE(poll(&ready, 1, 3000) == 1 && (ready.revents & POLLIN));
    length = sizeof(from);
    REQUIRE(syscall(SYS_recvfrom, sender, &reply, 1, 0, &from, &length) == 1
            && reply == 'D' && from.sin_addr.s_addr == htonl(INADDR_LOOPBACK));

    info.ipi_ifindex = INT_MAX;
    REQUIRE(inet_pton(AF_INET, "198.51.100.77", &info.ipi_spec_dst) == 1);
    memcpy(CMSG_DATA(header), &info, sizeof(info));
    errno = 0;
    REQUIRE(syscall(SYS_sendmsg, receiver, &message, 0) == -1 && errno == ENETUNREACH);
    info.ipi_spec_dst.s_addr = htonl(INADDR_ANY);
    memcpy(CMSG_DATA(header), &info, sizeof(info));
    errno = 0;
    REQUIRE(syscall(SYS_sendmsg, receiver, &message, 0) == -1 && errno == ENODEV);
    header->cmsg_len = CMSG_LEN(sizeof(info) - 1);
    errno = 0;
    REQUIRE(syscall(SYS_sendmsg, receiver, &message, 0) == -1 && errno == EINVAL);
    errno = 0;
    REQUIRE(syscall(SYS_recvfrom, sender, &reply, 1, MSG_DONTWAIT, NULL, NULL) == -1
            && (errno == EAGAIN || errno == EWOULDBLOCK));

    value = 0;
    REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO, &value, sizeof(value)) == 0);
    value = -1; length = sizeof(value);
    REQUIRE(syscall(SYS_getsockopt, receiver, IPPROTO_IP, IP_PKTINFO, &value, &length) == 0 && value == 0);
    /* Default Linux route_localnet forbids a loopback source on a physical
     * output interface. Rejection must not change the socket's next send.
     */
    unsigned int ethernet = if_nametoindex("eth0");
    REQUIRE(ethernet != 0);
    struct sockaddr_in external = client;
    REQUIRE(inet_pton(AF_INET, "10.0.2.100", &external.sin_addr) == 1);
    message.msg_name = &external;
    header->cmsg_len = CMSG_LEN(sizeof(info));
    info.ipi_ifindex = (int)ethernet;
    info.ipi_spec_dst.s_addr = htonl(INADDR_LOOPBACK);
    memcpy(CMSG_DATA(header), &info, sizeof(info));
    errno = 0;
    REQUIRE(syscall(SYS_sendmsg, receiver, &message, 0) == -1 && errno == EINVAL);
    REQUIRE(syscall(SYS_sendto, receiver, "E", 1, 0, &client, sizeof(client)) == 1);
    REQUIRE(poll(&ready, 1, 3000) == 1 && (ready.revents & POLLIN));
    length = sizeof(from);
    REQUIRE(syscall(SYS_recvfrom, sender, &reply, 1, 0, &from, &length) == 1
            && reply == 'E' && from.sin_addr.s_addr == htonl(INADDR_LOOPBACK));

    int local = syscall(SYS_socket, AF_UNIX, SOCK_DGRAM, 0);
    REQUIRE(local >= 0);
    errno = 0;
    int set_local = syscall(SYS_setsockopt, local, IPPROTO_IP, IP_PKTINFO, &one, sizeof(one));
    int set_error = errno;
    value = -1; length = sizeof(value); errno = 0;
    int get_local = syscall(SYS_getsockopt, local, IPPROTO_IP, IP_PKTINFO, &value, &length);
    int get_error = errno;
    close(local);
    REQUIRE(set_local == -1 && set_error == EOPNOTSUPP);
    REQUIRE(get_local == -1 && get_error == EOPNOTSUPP);

    REQUIRE(ipv4_packet_info_queue_lifecycle() == 0);
    result = 0;
out:
    if (receiver >= 0) close(receiver);
    if (sender >= 0) close(sender);
    return result;
}

int main(void)
{
    TEST_START("IPv4 packet-info receive and per-message reply contract");

    int one = 1;

    int s4 = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(s4 >= 0, "创建 AF_INET SOCK_DGRAM 套接字");

    CHECK(setsockopt(s4, IPPROTO_IP, IP_PKTINFO, &one, sizeof one) == 0,
          "setsockopt(IP_PKTINFO) 返回 0 (非 ENOPROTOOPT)");

    int v4 = -1;
    socklen_t l4 = sizeof v4;
    CHECK(getsockopt(s4, IPPROTO_IP, IP_PKTINFO, &v4, &l4) == 0,
          "getsockopt(IP_PKTINFO) 返回 0");
    CHECK(v4 == 1, "getsockopt(IP_PKTINFO) reports the enabled receive option");

    int s6 = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK(s6 >= 0, "创建 AF_INET6 SOCK_DGRAM 套接字");

    CHECK(setsockopt(s6, IPPROTO_IPV6, IPV6_RECVPKTINFO, &one, sizeof one) == 0,
          "setsockopt(IPV6_RECVPKTINFO) 返回 0 (非 ENOPROTOOPT)");

    int v6 = -1;
    socklen_t l6 = sizeof v6;
    CHECK(getsockopt(s6, IPPROTO_IPV6, IPV6_RECVPKTINFO, &v6, &l6) == 0,
          "getsockopt(IPV6_RECVPKTINFO) 返回 0");

    // 通用接受分支不得绕过既有协议族校验: AF_INET socket 上的 IPv6 pktinfo sockopt
    // 仍须返回 ENOPROTOOPT, 与 IPV6_TCLASS 等其他 IPv6 选项一致。
    errno = 0;
    CHECK(setsockopt(s4, IPPROTO_IPV6, IPV6_RECVPKTINFO, &one, sizeof one) == -1
              && errno == ENOPROTOOPT,
          "setsockopt(AF_INET, IPV6_RECVPKTINFO) 返回 ENOPROTOOPT");
    int vx = -1;
    socklen_t lx = sizeof vx;
    errno = 0;
    CHECK(getsockopt(s4, IPPROTO_IPV6, IPV6_RECVPKTINFO, &vx, &lx) == -1
              && errno == ENOPROTOOPT,
          "getsockopt(AF_INET, IPV6_RECVPKTINFO) 返回 ENOPROTOOPT");

    CHECK(ipv4_packet_info_contract() == 0, "IPv4 per-datagram metadata, peek, truncation and reply source");

    if (s4 >= 0)
        close(s4);
    if (s6 >= 0)
        close(s6);

    // 10 = 本文件 CHECK 总数; 少跑 -> FAIL, 堵死假阳性。
    TEST_DONE(10);
}
