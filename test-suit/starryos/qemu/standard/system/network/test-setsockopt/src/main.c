#define _GNU_SOURCE
#include "test_framework.h"
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/ip_icmp.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

static long set_broadcast(int fd, int value)
{
    return syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                   &value, sizeof(value));
}

static void check_broadcast(int fd, int expected)
{
    int value = -1;
    socklen_t length = sizeof(value);
    CHECK_RET(syscall(SYS_getsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                      &value, &length), 0, "read SO_BROADCAST");
    CHECK(value == expected, "SO_BROADCAST has the expected normalized value");
    CHECK(length == sizeof(value), "SO_BROADCAST returns an integer");
}

static void test_broadcast_state(int domain, int type, int protocol)
{
    printf("BROADCAST_SOCKET: domain=%d type=%d protocol=%d\n", domain, type, protocol);
    int fd = socket(domain, type, protocol);
    if (domain == AF_PACKET && fd < 0 && (errno == EPERM || errno == EACCES)) {
        printf("SKIP: AF_PACKET state checks require CAP_NET_RAW\n");
        return;
    }
    CHECK(fd >= 0, "create socket for broadcast state checks");
    if (fd < 0)
        return;

    check_broadcast(fd, 0);
    const int values[] = {2, 0, -1};
    for (unsigned int i = 0; i < sizeof(values) / sizeof(values[0]); i++) {
        CHECK_RET(set_broadcast(fd, values[i]), 0, "set broadcast boolean");
        check_broadcast(fd, values[i] != 0);
    }

    int alias = dup(fd);
    CHECK(alias >= 0, "duplicate descriptor for shared socket state");
    if (alias >= 0) {
        CHECK_RET(set_broadcast(alias, 0), 0, "change flag through duplicate");
        check_broadcast(fd, 0);
        close(alias);
    }
    close(fd);
}

static void test_broadcast_arguments(void)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(fd >= 0, "create UDP socket for broadcast arguments");
    if (fd < 0)
        return;
    int values[2] = {7, 0};
    CHECK_RET(syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                      values, sizeof(values)), 0, "accept trailing option bytes");
    check_broadcast(fd, 1);
    CHECK_ERR(syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                      values, sizeof(int) - 1), EINVAL, "reject short integer");
    CHECK_ERR(syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                      values, (socklen_t)-1), EINVAL, "reject negative option length");
    CHECK_ERR(syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                      (void *)1, sizeof(int)), EFAULT, "reject unreadable option");
    check_broadcast(fd, 1);

    unsigned char bytes[4] = {0xaa, 0xaa, 0xaa, 0xaa};
    socklen_t length = 1;
    CHECK_RET(syscall(SYS_getsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                      bytes, &length), 0, "truncate option output to caller capacity");
    CHECK(length == 1 && bytes[0] == 1 && bytes[1] == 0xaa,
          "truncated query preserves bytes beyond capacity");
    length = 0;
    CHECK_RET(syscall(SYS_getsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                      (void *)1, &length), 0, "zero capacity does not access output");
    CHECK(length == 0, "zero-capacity query reports zero bytes");
    length = (socklen_t)-1;
    CHECK_ERR(syscall(SYS_getsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                      bytes, &length), EINVAL, "reject negative query capacity");
    CHECK_ERR(syscall(SYS_setsockopt, -1, SOL_SOCKET, SO_BROADCAST,
                      (void *)1, 0), EBADF, "fd error precedes option errors");
    CHECK_ERR(syscall(SYS_getsockopt, -1, SOL_SOCKET, SO_BROADCAST,
                      (void *)1, (void *)1), EBADF, "fd error precedes query pointer errors");
    int regular = open("/dev/null", O_RDONLY);
    CHECK(regular >= 0, "open ordinary file for error priority");
    if (regular >= 0) {
        CHECK_ERR(syscall(SYS_setsockopt, regular, SOL_SOCKET, SO_BROADCAST,
                          (void *)1, 0), ENOTSOCK, "socket type error precedes option errors");
        CHECK_ERR(syscall(SYS_getsockopt, regular, SOL_SOCKET, SO_BROADCAST,
                          (void *)1, (void *)1), ENOTSOCK, "socket type error precedes query errors");
        close(regular);
    }

    pid_t child = fork();
    CHECK(child >= 0, "fork process sharing the socket");
    if (child == 0)
        _exit(set_broadcast(fd, 0) == 0 ? 0 : 1);
    if (child > 0) {
        int status = -1;
        CHECK_RET(waitpid(child, &status, 0), child, "wait for child option update");
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, "child sets broadcast flag");
        check_broadcast(fd, 0);
    }
    close(fd);
}

static void test_broadcast_datagrams(void)
{
    int receiver = socket(AF_INET, SOCK_DGRAM, 0);
    int sender = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(receiver >= 0 && sender >= 0, "create UDP broadcast endpoints");
    if (receiver < 0 || sender < 0) {
        if (receiver >= 0) close(receiver);
        if (sender >= 0) close(sender);
        return;
    }
    struct sockaddr_in destination = {.sin_family = AF_INET};
    CHECK_RET(bind(receiver, (struct sockaddr *)&destination, sizeof(destination)),
              0, "bind broadcast receiver on an ephemeral port");
    socklen_t length = sizeof(destination);
    CHECK_RET(getsockname(receiver, (struct sockaddr *)&destination, &length),
              0, "obtain receiver port");
    destination.sin_addr.s_addr = htonl(0x7fffffff); /* 127.255.255.255, loopback /8 broadcast. */
    const char payload[] = "starry-broadcast";
    CHECK_ERR(syscall(SYS_sendto, sender, payload, sizeof(payload), 0,
                      &destination, sizeof(destination)), EACCES,
              "broadcast send requires SO_BROADCAST");
    CHECK_ERR(syscall(SYS_connect, sender, &destination, sizeof(destination)),
              EACCES, "broadcast connect requires SO_BROADCAST");
    struct sockaddr_in limited = destination;
    limited.sin_addr.s_addr = htonl(INADDR_BROADCAST);
    CHECK_ERR(syscall(SYS_sendto, sender, payload, sizeof(payload), 0,
                      &limited, sizeof(limited)), EACCES,
              "limited broadcast also requires permission");
    CHECK_RET(set_broadcast(sender, 1), 0, "enable UDP broadcasting");
    CHECK_RET(syscall(SYS_sendto, sender, payload, sizeof(payload), 0,
                      &destination, sizeof(destination)), sizeof(payload),
              "enabled socket sends loopback broadcast");
    struct pollfd ready = {.fd = receiver, .events = POLLIN};
    int polled = poll(&ready, 1, 2000);
    CHECK(polled == 1 && (ready.revents & POLLIN), "broadcast payload reaches receiver");
    if (polled == 1 && (ready.revents & POLLIN)) {
        char received[sizeof(payload)] = {0};
        CHECK_RET(syscall(SYS_recvfrom, receiver, received, sizeof(received),
                          MSG_DONTWAIT, NULL, NULL), sizeof(payload), "read broadcast payload");
        CHECK(memcmp(received, payload, sizeof(payload)) == 0, "broadcast payload is intact");
    }

    CHECK_RET(syscall(SYS_sendto, sender, "ab", 2, MSG_MORE,
                      &destination, sizeof(destination)), 2, "start authorized broadcast cork");
    CHECK_RET(set_broadcast(sender, 0), 0, "disable flag after cork route is captured");
    CHECK_RET(syscall(SYS_sendto, sender, "cd", 2, MSG_MORE,
                      &destination, sizeof(destination)), 2, "pending cork retains authorization");
    CHECK_RET(syscall(SYS_sendto, sender, "ef", 2, 0,
                      &destination, sizeof(destination)), 2, "flush previously authorized cork");
    ready.revents = 0;
    polled = poll(&ready, 1, 2000);
    CHECK(polled == 1 && (ready.revents & POLLIN), "corked broadcast reaches receiver");
    if (polled == 1 && (ready.revents & POLLIN)) {
        char received[6] = {0};
        CHECK_RET(syscall(SYS_recvfrom, receiver, received, sizeof(received),
                          MSG_DONTWAIT, NULL, NULL), sizeof(received), "read combined broadcast");
        CHECK(memcmp(received, "abcdef", sizeof(received)) == 0, "broadcast cork preserves chunks");
    }
    CHECK_RET(set_broadcast(sender, 1), 0, "reenable flag for a new route");
    CHECK_RET(syscall(SYS_connect, sender, &destination, sizeof(destination)),
              0, "enabled socket connects to broadcast destination");
    CHECK_RET(syscall(SYS_sendmsg, sender, &(struct msghdr){
                  .msg_iov = &(struct iovec){.iov_base = (void *)payload, .iov_len = sizeof(payload)},
                  .msg_iovlen = 1}, 0), sizeof(payload), "connected sendmsg uses broadcast peer");
    CHECK_RET(syscall(SYS_write, sender, payload, sizeof(payload)),
              sizeof(payload), "connected write uses broadcast peer");

    struct iovec vector = {.iov_base = (void *)payload, .iov_len = sizeof(payload)};
    struct mmsghdr batch = {.msg_hdr = {
        .msg_name = &destination, .msg_namelen = sizeof(destination),
        .msg_iov = &vector, .msg_iovlen = 1}};
    CHECK_RET(syscall(SYS_sendmmsg, sender, &batch, 1, 0), 1,
              "sendmmsg sends an authorized broadcast");
    CHECK(batch.msg_len == sizeof(payload), "sendmmsg reports the datagram length");
    CHECK_RET(set_broadcast(sender, 0), 0, "disable UDP broadcasting");
    CHECK_RET(syscall(SYS_writev, sender, &vector, 1), sizeof(payload),
              "connected cached route retains authorization after disabling flag");
    CHECK_ERR(syscall(SYS_sendto, sender, payload, sizeof(payload), 0,
                      &destination, sizeof(destination)), EACCES,
              "new explicit broadcast send observes disabled flag");
    CHECK_ERR(syscall(SYS_sendmsg, sender, &batch.msg_hdr, 0), EACCES,
              "explicit sendmsg observes disabled flag");
    CHECK_ERR(syscall(SYS_sendmmsg, sender, &batch, 1, 0), EACCES,
              "explicit sendmmsg observes disabled flag");
    CHECK_ERR(syscall(SYS_connect, sender, &destination, sizeof(destination)),
              EACCES, "new broadcast connect observes disabled flag");
    close(sender);
    close(receiver);

    sender = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(sender >= 0, "create explicitly bound broadcast sender");
    if (sender >= 0) {
        struct sockaddr_in source = {.sin_family = AF_INET,
                                    .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
        CHECK_RET(bind(sender, (struct sockaddr *)&source, sizeof(source)),
                  0, "bind sender to a concrete local address");
        CHECK_ERR(syscall(SYS_sendto, sender, payload, sizeof(payload), 0,
                          &destination, sizeof(destination)), EACCES,
                  "concrete source binding does not bypass broadcast permission");
        close(sender);
    }
}

static void test_icmp_broadcast(int type)
{
    printf("ICMP broadcast permissions (%s)\n", type == SOCK_RAW ? "raw" : "ping");
    int fd = socket(AF_INET, type, IPPROTO_ICMP);
    CHECK(fd >= 0, "create IPv4 ICMP socket");
    if (fd < 0)
        return;

    /* Echo request with zero identifier and sequence, including its checksum. */
    struct icmphdr echo = {.type = ICMP_ECHO, .checksum = htons(0xf7ff)};
    struct sockaddr_in broadcast = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(0x7fffffff)};
    struct sockaddr_in limited = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_BROADCAST)};
    struct sockaddr_in loopback = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    struct sockaddr_in address = {0};
    socklen_t length = sizeof(address);

    check_broadcast(fd, 0);
    CHECK_ERR(syscall(SYS_connect, fd, &broadcast, sizeof(broadcast)), EACCES,
              "ICMP broadcast connect requires permission");
    CHECK_ERR(syscall(SYS_getpeername, fd, &address, &length), ENOTCONN,
              "denied ICMP connect leaves no peer");
    length = sizeof(address);
    CHECK_RET(syscall(SYS_getsockname, fd, &address, &length), 0, "read ICMP local address");
    CHECK(address.sin_addr.s_addr == htonl(INADDR_ANY), "denied ICMP connect leaves source unset");
    CHECK_ERR(syscall(SYS_sendto, fd, &echo, sizeof(echo), 0, &broadcast, sizeof(broadcast)),
              EACCES, "ICMP loopback broadcast requires permission");
    CHECK_ERR(syscall(SYS_sendto, fd, &echo, sizeof(echo), 0, &limited, sizeof(limited)),
              EACCES, "ICMP limited broadcast requires permission");

    CHECK_RET(set_broadcast(fd, 1), 0, "enable ICMP broadcast");
    check_broadcast(fd, 1);
    CHECK_RET(syscall(SYS_sendto, fd, &echo, sizeof(echo), 0, &broadcast, sizeof(broadcast)),
              sizeof(echo), "authorized ICMP broadcast send succeeds");
    CHECK_RET(syscall(SYS_connect, fd, &broadcast, sizeof(broadcast)), 0,
              "authorized ICMP broadcast connect succeeds");
    CHECK_RET(syscall(SYS_write, fd, &echo, sizeof(echo)), sizeof(echo),
              "connected ICMP broadcast send succeeds");
    CHECK_RET(set_broadcast(fd, 0), 0, "disable ICMP broadcast after connect");
    CHECK_ERR(syscall(SYS_write, fd, &echo, sizeof(echo)), EACCES,
              "connected ICMP send rechecks broadcast permission");
    close(fd);

    fd = socket(AF_INET, type, IPPROTO_ICMP);
    CHECK(fd >= 0, "create ICMP socket for explicit source binding");
    if (fd < 0)
        return;
    CHECK_RET(syscall(SYS_bind, fd, &loopback, sizeof(loopback)), 0, "bind ICMP source");
    CHECK_ERR(syscall(SYS_connect, fd, &broadcast, sizeof(broadcast)), EACCES,
              "bound ICMP connect still requires broadcast permission");
    struct iovec vector = {.iov_base = &echo, .iov_len = sizeof(echo)};
    struct mmsghdr batch[2] = {
        {.msg_hdr = {.msg_name = &loopback, .msg_namelen = sizeof(loopback),
                     .msg_iov = &vector, .msg_iovlen = 1}},
        {.msg_hdr = {.msg_name = &broadcast, .msg_namelen = sizeof(broadcast),
                     .msg_iov = &vector, .msg_iovlen = 1}},
    };
    CHECK_ERR(syscall(SYS_sendmsg, fd, &batch[1].msg_hdr, 0), EACCES,
              "bound ICMP send still requires broadcast permission");
    CHECK_RET(syscall(SYS_sendmmsg, fd, batch, 2, 0), 1,
              "ICMP batch sends unicast and stops at denied broadcast");
    CHECK(batch[0].msg_len == sizeof(echo) && batch[1].msg_len == 0,
          "only the ICMP unicast length is reported");
    close(fd);
}

int test_socket_names(void);

int test_tcp_ipv4_ttl(void);

int main(void)
{
    TEST_START("setsockopt");
    CHECK_RET(test_tcp_ipv4_ttl(), 0, "tcp ttl");
    CHECK_RET(test_socket_names(), 0, "socket names");

    /* ================================================================
     * 1. SO_REUSEADDR — set then verify via getsockopt
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(fd >= 0, "create TCP socket");

        int flag = 1;
        CHECK_RET(setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &flag, sizeof(flag)), 0,
                  "setsockopt SO_REUSEADDR=1");

        int verify = 0;
        socklen_t len = sizeof(verify);
        CHECK_RET(getsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &verify, &len), 0,
                  "getsockopt SO_REUSEADDR");
        CHECK(verify == 1,
              "SO_REUSEADDR is 1");

        close(fd);
    }

    /* ================================================================
     * 2. SO_KEEPALIVE — set then verify
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(fd >= 0, "create TCP socket");

        int flag = 1;
        CHECK_RET(setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &flag, sizeof(flag)), 0,
                  "setsockopt SO_KEEPALIVE=1");

        int verify = 0;
        socklen_t len = sizeof(verify);
        CHECK_RET(getsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &verify, &len), 0,
                  "getsockopt SO_KEEPALIVE");
        CHECK(verify == 1,
              "SO_KEEPALIVE is 1");

        close(fd);
    }

    /* ================================================================
     * 3. TCP_NODELAY — set then verify
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(fd >= 0, "create TCP socket");

        int flag = 1;
        CHECK_RET(setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &flag, sizeof(flag)), 0,
                  "setsockopt TCP_NODELAY=1");

        int verify = 0;
        socklen_t len = sizeof(verify);
        CHECK_RET(getsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &verify, &len), 0,
                  "getsockopt TCP_NODELAY");
        CHECK(verify == 1,
              "TCP_NODELAY is 1");

        close(fd);
    }

    /* ================================================================
     * 4. 无效 optname — ENOPROTOOPT
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(fd >= 0, "create socket for invalid optname test");

        int val = 1;
        CHECK_ERR(setsockopt(fd, SOL_SOCKET, 999, &val, sizeof(val)),
                  ENOPROTOOPT, "setsockopt with invalid optname returns ENOPROTOOPT");

        close(fd);
    }

    /* ================================================================
     * 5. 无效 fd (-1) — EBADF
     * ================================================================ */
    {
        int val = 1;
        CHECK_ERR(setsockopt(-1, SOL_SOCKET, SO_REUSEADDR, &val, sizeof(val)),
                  EBADF, "setsockopt(fd=-1) returns EBADF");
    }

    /* ================================================================
     * 6. 已关闭 fd — EBADF
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(fd >= 0, "create socket for close test");
        close(fd);

        int val = 1;
        CHECK_ERR(setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &val, sizeof(val)),
                  EBADF, "setsockopt on closed fd returns EBADF");
    }

    /* ================================================================
     * 7. 非 socket fd — ENOTSOCK
     * ================================================================ */
    {
        int fd = open("/dev/null", O_RDONLY);
        CHECK(fd >= 0, "open /dev/null for non-socket test");

        int val = 1;
        CHECK_ERR(setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &val, sizeof(val)),
                  ENOTSOCK, "setsockopt on non-socket fd returns ENOTSOCK");

        close(fd);
    }

    /* SO_BROADCAST must validate the descriptor before accepting the option. */
    {
        int val = 1;
        int fd = socket(AF_INET, SOCK_DGRAM, 0);
        CHECK(fd >= 0, "create UDP socket for SO_BROADCAST");
        if (fd >= 0) {
            CHECK_RET(syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                              &val, sizeof(val)),
                      0, "SO_BROADCAST on a UDP socket succeeds");
            CHECK_RET(close(fd), 0, "close UDP socket before descriptor check");
            CHECK_ERR(syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                              &val, sizeof(val)),
                      EBADF, "SO_BROADCAST on a closed fd returns EBADF");
        }

        CHECK_ERR(syscall(SYS_setsockopt, -1, SOL_SOCKET, SO_BROADCAST,
                          &val, sizeof(val)),
                  EBADF, "SO_BROADCAST on fd=-1 returns EBADF");

        fd = open("/dev/null", O_RDONLY);
        CHECK(fd >= 0, "open /dev/null for SO_BROADCAST descriptor check");
        if (fd >= 0) {
            CHECK_ERR(syscall(SYS_setsockopt, fd, SOL_SOCKET, SO_BROADCAST,
                              &val, sizeof(val)),
                      ENOTSOCK, "SO_BROADCAST on /dev/null returns ENOTSOCK");
            CHECK_RET(close(fd), 0, "close non-socket descriptor");
        }
    }

    test_broadcast_state(AF_INET, SOCK_DGRAM, 0);
    test_broadcast_state(AF_INET, SOCK_STREAM, 0);
    test_broadcast_state(AF_INET6, SOCK_DGRAM, 0);
    test_broadcast_state(AF_UNIX, SOCK_DGRAM, 0);
    test_broadcast_state(AF_NETLINK, SOCK_RAW, 0); /* NETLINK_ROUTE */
    test_broadcast_state(AF_PACKET, SOCK_DGRAM, htons(0x0806)); /* ETH_P_ARP */
    test_broadcast_arguments();
    test_broadcast_datagrams();
    test_icmp_broadcast(SOCK_RAW);
    test_icmp_broadcast(SOCK_DGRAM);

    TEST_DONE();
}
