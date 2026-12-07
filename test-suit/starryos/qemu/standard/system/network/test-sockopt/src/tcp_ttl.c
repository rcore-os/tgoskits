#define _GNU_SOURCE
#include "test_framework.h"

#include <arpa/inet.h>
#include <fcntl.h>
#include <net/if.h>
#include <net/route.h>
#include <poll.h>
#include <stdint.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define TEST_TUNSETIFF 0x400454caUL
#define TEST_IFF_TUN 1
#define TEST_IFF_NO_PI 0x1000
#define LOCAL_IP 0x0a630701U
#define PEER_IP 0x0a630702U

static int ttl_get(int fd)
{
    int value = -9;
    socklen_t length = sizeof(value);
    if (syscall(SYS_getsockopt, fd, IPPROTO_IP, IP_TTL, &value, &length) != 0 ||
        length != sizeof(value))
        return -1;
    return value;
}

static int ttl_set(int fd, int value)
{
    return syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_TTL, &value, sizeof(value));
}

static void ttl_options(void)
{
    int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    int other = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    CHECK(fd >= 0 && other >= 0, "create independent TCP sockets");
    if (fd < 0 || other < 0) goto out;
    int default_ttl = ttl_get(fd);
    CHECK(default_ttl == 64, "TCP uses the configured Linux/control default TTL");
    const int valid[] = {1, 37, 255};
    for (unsigned i = 0; i < sizeof(valid) / sizeof(valid[0]); ++i) {
        CHECK(ttl_set(fd, valid[i]) == 0 && ttl_get(fd) == valid[i],
              "TCP TTL accepts the nonzero byte range");
    }
    const int invalid[] = {0, 256, -2};
    for (unsigned i = 0; i < sizeof(invalid) / sizeof(invalid[0]); ++i) {
        errno = 0;
        int result = ttl_set(fd, invalid[i]);
        CHECK(result == -1 && errno == EINVAL && ttl_get(fd) == 255,
              "invalid TTL is rejected without changing the previous value");
    }
    CHECK(ttl_set(fd, -1) == 0 && ttl_get(fd) == default_ttl,
          "minus one restores the default policy");
    unsigned char byte = 255;
    CHECK(syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_TTL, &byte, 1) == 0 &&
              ttl_get(fd) == 255, "one-byte TTL input is unsigned");
    errno = 0;
    int result = syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_TTL, &byte, 0);
    CHECK(result == -1 && errno == EINVAL && ttl_get(fd) == 255,
          "empty TTL input is rejected without mutation");
    for (socklen_t length = 0; length < sizeof(int); ++length) {
        unsigned char value[4] = {0xa5, 0xa5, 0xa5, 0xa5};
        socklen_t returned = length;
        int ret = syscall(SYS_getsockopt, fd, IPPROTO_IP, IP_TTL, value, &returned);
        CHECK(ret == 0 && returned == (length ? 1U : 0U) &&
                  value[0] == (length ? 255 : 0xa5) && value[1] == 0xa5,
              "short TTL output follows Linux byte length and preserves adjacent bytes");
    }
    socklen_t overlap = 1;
    unsigned char expected[sizeof(overlap)];
    memcpy(expected, &overlap, sizeof(expected));
    expected[0] = 255;
    CHECK(syscall(SYS_getsockopt, fd, IPPROTO_IP, IP_TTL, &overlap, &overlap) == 0 &&
              memcmp(&overlap, expected, sizeof(expected)) == 0,
          "short TTL output writes length before an overlapping value");
    int alias = dup(fd);
    CHECK(alias >= 0 && ttl_set(alias, 53) == 0 && ttl_get(fd) == 53 &&
              ttl_get(other) == default_ttl,
          "dup shares TTL while independent sockets retain their own policy");
    if (alias >= 0) close(alias);
out:
    if (fd >= 0) close(fd);
    if (other >= 0) close(other);
}

static uint16_t read16(const unsigned char *p)
{
    return (uint16_t)((unsigned)p[0] << 8 | p[1]);
}

static uint32_t read32(const unsigned char *p)
{
    return (uint32_t)p[0] << 24 | (uint32_t)p[1] << 16 | (uint32_t)p[2] << 8 | p[3];
}

static void write16(unsigned char *p, uint16_t value)
{
    p[0] = value >> 8;
    p[1] = value;
}

static void write32(unsigned char *p, uint32_t value)
{
    p[0] = value >> 24;
    p[1] = value >> 16;
    p[2] = value >> 8;
    p[3] = value;
}

static uint16_t checksum(const unsigned char *p, size_t length)
{
    uint32_t sum = 0;
    for (size_t i = 0; i < length; i += 2)
        sum += (uint16_t)((unsigned)p[i] << 8 | (i + 1 < length ? p[i + 1] : 0));
    while (sum >> 16) sum = (sum & 0xffff) + (sum >> 16);
    return (uint16_t)~sum;
}

struct segment {
    uint32_t sequence;
    unsigned char ttl;
};

/* All packets stay on this test's nonpersistent TUN interface. */
static int peer_segment(int tun, uint16_t peer_port, uint16_t local_port,
                        uint32_t sequence, uint32_t acknowledgement, unsigned char flags)
{
    unsigned char packet[40] = {0x45};
    packet[8] = 64;
    packet[9] = IPPROTO_TCP;
    write16(packet + 2, sizeof(packet));
    write32(packet + 12, PEER_IP);
    write32(packet + 16, LOCAL_IP);
    write16(packet + 20, peer_port);
    write16(packet + 22, local_port);
    write32(packet + 24, sequence);
    write32(packet + 28, acknowledgement);
    packet[32] = 5 << 4;
    packet[33] = flags;
    write16(packet + 34, 4096);
    unsigned char pseudo[32] = {0};
    memcpy(pseudo, packet + 12, 8);
    pseudo[9] = IPPROTO_TCP;
    write16(pseudo + 10, 20);
    memcpy(pseudo + 12, packet + 20, 20);
    write16(packet + 36, checksum(pseudo, sizeof(pseudo)));
    write16(packet + 10, checksum(packet, 20));
    return write(tun, packet, sizeof(packet)) == (ssize_t)sizeof(packet) ? 0 : -1;
}

static long long monotonic_ms(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return -1;
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static int emitted_segment(int tun, uint16_t local_port, uint16_t peer_port,
                           unsigned char flags, int need_data, struct segment *out)
{
    long long deadline = monotonic_ms() + 3000;
    for (;;) {
        long long remaining = deadline - monotonic_ms();
        if (remaining <= 0) { errno = ETIMEDOUT; return -1; }
        struct pollfd wait = {.fd = tun, .events = POLLIN};
        int ready = poll(&wait, 1, (int)remaining);
        if (ready < 0 && errno == EINTR) continue;
        if (ready <= 0) { errno = ready == 0 ? ETIMEDOUT : errno; return -1; }
        unsigned char packet[4096];
        ssize_t size = read(tun, packet, sizeof(packet));
        if (size < 0 && (errno == EAGAIN || errno == EINTR)) continue;
        if (size < 40 || packet[0] >> 4 != 4 || packet[9] != IPPROTO_TCP) continue;
        unsigned offset = (packet[0] & 15) * 4;
        if (offset < 20 || (unsigned)size < offset + 20 ||
            read32(packet + 12) != LOCAL_IP || read32(packet + 16) != PEER_IP ||
            read16(packet + offset) != local_port || read16(packet + offset + 2) != peer_port ||
            (packet[offset + 13] & flags) != flags) continue;
        unsigned header = (packet[offset + 12] >> 4) * 4;
        if (need_data && read16(packet + 2) <= offset + header) continue;
        out->ttl = packet[8];
        out->sequence = read32(packet + offset + 4);
        return 0;
    }
}

static int interface_address(int ctl, const char *name, unsigned long request, uint32_t ip)
{
    struct ifreq ifr = {0};
    strcpy(ifr.ifr_name, name);
    struct sockaddr_in address = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(ip)};
    memcpy(&ifr.ifr_addr, &address, sizeof(address));
    return ioctl(ctl, request, &ifr);
}

static int setup_tun(int ctl)
{
    int tun = open("/dev/net/tun", O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (tun < 0) return -1;
    struct ifreq ifr = {.ifr_flags = TEST_IFF_TUN | TEST_IFF_NO_PI};
    strcpy(ifr.ifr_name, "ttltst0");
    if (ioctl(tun, TEST_TUNSETIFF, &ifr) != 0 ||
        interface_address(ctl, ifr.ifr_name, SIOCSIFADDR, LOCAL_IP) != 0 ||
        interface_address(ctl, ifr.ifr_name, SIOCSIFNETMASK, 0xffffff00U) != 0) goto fail;
    if (ioctl(ctl, SIOCGIFFLAGS, &ifr) != 0) goto fail;
    ifr.ifr_flags |= IFF_UP;
    if (ioctl(ctl, SIOCSIFFLAGS, &ifr) != 0) goto fail;
    struct rtentry route = {0};
    struct sockaddr_in destination = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(LOCAL_IP & 0xffffff00U)};
    struct sockaddr_in netmask = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(0xffffff00U)};
    memcpy(&route.rt_dst, &destination, sizeof(destination));
    memcpy(&route.rt_genmask, &netmask, sizeof(netmask));
    route.rt_flags = RTF_UP;
    route.rt_dev = ifr.ifr_name;
    if (ioctl(ctl, SIOCADDRT, &route) != 0 && errno != EEXIST) goto fail;
    return tun;
fail:
    close(tun);
    return -1;
}

static void mapped_address(struct sockaddr_in6 *address, uint32_t ipv4, uint16_t port)
{
    *address = (struct sockaddr_in6){.sin6_family = AF_INET6, .sin6_port = htons(port)};
    address->sin6_addr.s6_addr[10] = 0xff;
    address->sin6_addr.s6_addr[11] = 0xff;
    uint32_t network_address = htonl(ipv4);
    memcpy(address->sin6_addr.s6_addr + 12, &network_address, sizeof(network_address));
}

static int bound_tcp(int domain, uint16_t *port)
{
    int fd = socket(domain, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    union {
        struct sockaddr address;
        struct sockaddr_in ipv4;
        struct sockaddr_in6 ipv6;
    } local = {0};
    socklen_t length;
    if (domain == AF_INET6) {
        mapped_address(&local.ipv6, LOCAL_IP, 0);
        length = sizeof(local.ipv6);
    } else {
        local.ipv4 = (struct sockaddr_in){.sin_family = AF_INET,
                                        .sin_addr.s_addr = htonl(LOCAL_IP)};
        length = sizeof(local.ipv4);
    }
    if (bind(fd, &local.address, length) != 0 ||
        getsockname(fd, &local.address, &length) != 0) {
        close(fd);
        return -1;
    }
    *port = ntohs(domain == AF_INET6 ? local.ipv6.sin6_port : local.ipv4.sin_port);
    return fd;
}

static void passive_wire(int tun)
{
    uint16_t port;
    int listener = bound_tcp(AF_INET, &port), child = -1;
    CHECK(listener >= 0, "bind the TUN-local passive socket");
    if (listener < 0) return;
    CHECK(ttl_set(listener, 37) == 0 && listen(listener, 2) == 0,
          "configure listener TTL before SYN");
    struct segment reply = {0};
    int result = peer_segment(tun, 43001, port, 100, 0, 2);
    CHECK(result == 0 && emitted_segment(tun, port, 43001, 0x12, 0, &reply) == 0 && reply.ttl == 37,
          "the actual passive SYNACK carries listener TTL");
    CHECK(ttl_set(listener, 53) == 0, "change listener while the handshake is pending");
    result = peer_segment(tun, 43001, port, 100, 0, 2);
    CHECK(result == 0 && emitted_segment(tun, port, 43001, 0x12, 0, &reply) == 0 && reply.ttl == 53,
          "pending SYNACK uses the live listener TTL");
    CHECK(peer_segment(tun, 43001, port, 101, reply.sequence + 1, 0x10) == 0,
          "complete the passive handshake");
    struct pollfd ready = {.fd = listener, .events = POLLIN};
    CHECK(poll(&ready, 1, 3000) == 1 && (ready.revents & POLLIN), "observe ready before changing listener");
    CHECK(ttl_set(listener, 71) == 0, "change listener after the child is ready");
    child = accept4(listener, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
    CHECK(child >= 0 && ttl_get(child) == 53 && ttl_get(listener) == 71,
          "accepted child freezes TTL at handshake completion");
    if (child < 0) goto out;
    CHECK(send(child, "x", 1, MSG_NOSIGNAL) == 1 &&
              emitted_segment(tun, port, 43001, 0x10, 1, &reply) == 0 && reply.ttl == 53,
          "accepted data keeps its inherited wire TTL");
    CHECK(ttl_set(child, 91) == 0 && ttl_get(child) == 91 && ttl_get(listener) == 71,
          "accepted socket owns an independent mutable TTL");
out:
    if (child >= 0) close(child);
    close(listener);
}

static void active_wire(int tun)
{
    uint16_t port;
    int fd = bound_tcp(AF_INET6, &port);
    CHECK(fd >= 0, "bind the IPv4-mapped IPv6 active socket on the private TUN");
    if (fd < 0) return;
    CHECK(ttl_set(fd, 23) == 0, "set active TTL before connecting");
    struct sockaddr_in6 peer;
    mapped_address(&peer, PEER_IP, 43002);
    errno = 0;
    int result = connect(fd, (struct sockaddr *)&peer, sizeof(peer));
    CHECK(result == -1 && errno == EINPROGRESS, "start the nonblocking active handshake");
    struct segment packet = {0};
    result = emitted_segment(tun, port, 43002, 2, 0, &packet);
    CHECK(result == 0 && packet.ttl == 23, "the actual IPv4-mapped active SYN carries configured TTL");
    CHECK(result == 0 && peer_segment(tun, 43002, port, 900, packet.sequence + 1, 0x12) == 0,
          "answer the active SYN on the private TUN link");
    struct pollfd ready = {.fd = fd, .events = POLLOUT};
    CHECK(poll(&ready, 1, 3000) == 1 && (ready.revents & POLLOUT), "observe completed active connection");
    CHECK(ttl_set(fd, -1) == 0 && ttl_get(fd) == 64 && send(fd, "y", 1, MSG_NOSIGNAL) == 1 &&
              emitted_segment(tun, port, 43002, 0x10, 1, &packet) == 0 && packet.ttl == 64,
          "restoring default TTL changes actual connected output");
    close(fd);
}

int test_tcp_ipv4_ttl(void)
{
    TEST_START("TCP IPv4 TTL lifecycle and transmitted packets");
    ttl_options();
    int ctl = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    int tun = ctl >= 0 ? setup_tun(ctl) : -1;
    CHECK(tun >= 0, "create a private nonpersistent TUN IPv4 link");
    if (tun >= 0) {
        passive_wire(tun);
        active_wire(tun);
        close(tun);
    }
    if (ctl >= 0) close(ctl);
    TEST_DONE();
}
