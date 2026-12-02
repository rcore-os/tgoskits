#define _GNU_SOURCE
#include "test_framework.h"
#include <netinet/in.h>
#include <arpa/inet.h>
#include <net/if.h>
#include <poll.h>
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

static int read_packet(int fd, int flags, char expected, const char *destination,
                       unsigned int ifindex, int short_control)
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
        .msg_controllen = short_control ? CMSG_LEN(0) : sizeof(control.bytes),
    };
    int result = -1;
    memset(&control, 0, sizeof(control));
    REQUIRE(poll(&ready, 1, 3000) == 1 && (ready.revents & POLLIN));
    REQUIRE(syscall(SYS_recvmsg, fd, &message, flags) == 1);
    REQUIRE(payload == expected && peer.sin_family == AF_INET);
    if (short_control) {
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
                && info.ipi_spec_dst.s_addr == wanted.s_addr
                && info.ipi_addr.s_addr == wanted.s_addr);
        REQUIRE(CMSG_NXTHDR(&message, header) == NULL);
    }
    result = 0;
out:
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
    REQUIRE(read_packet(receiver, MSG_PEEK, 'A', "127.0.0.1", lo, 0) == 0);
    REQUIRE(read_packet(receiver, 0, 'A', "127.0.0.1", lo, 1) == 0);
    REQUIRE(read_packet(receiver, 0, 'B', "127.0.0.53", lo, 0) == 0);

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

    value = 0;
    REQUIRE(syscall(SYS_setsockopt, receiver, IPPROTO_IP, IP_PKTINFO, &value, sizeof(value)) == 0);
    value = -1; length = sizeof(value);
    REQUIRE(syscall(SYS_getsockopt, receiver, IPPROTO_IP, IP_PKTINFO, &value, &length) == 0 && value == 0);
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
