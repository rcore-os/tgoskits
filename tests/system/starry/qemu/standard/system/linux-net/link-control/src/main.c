// SPDX-License-Identifier: MIT
// An isolated TAP peer exercises rtnetlink, raw ingress and ARP egress.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <linux/capability.h>
#include <linux/if_ether.h>
#include <linux/if_packet.h>
#include <linux/if_tun.h>
#include <linux/rtnetlink.h>
#include <poll.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { \
    fprintf(stderr, "link-control FAIL at %d: %s (%s)\n", __LINE__, #x, strerror(errno)); \
    exit(1); \
} } while (0)

static const char name[] = "tapprobe0";
static const uint8_t ip[] = {192, 0, 2, 1};
static const uint8_t peer_ip[] = {192, 0, 2, 9};
static const uint8_t peer_mac[] = {2, 0x45, 0x23, 0xab, 0xcd, 9};
static uint8_t mac[6];
static int index_tap;

static void readable(int fd)
{
    struct pollfd p = {.fd = fd, .events = POLLIN};
    CHECK(poll(&p, 1, 3000) == 1 && (p.revents & POLLIN));
}

static int link_record(struct nlmsghdr *h, int configured)
{
    CHECK(h->nlmsg_len >= NLMSG_LENGTH(sizeof(struct ifinfomsg)));
    struct ifinfomsg *link = NLMSG_DATA(h);
    int left = IFLA_PAYLOAD(h);
    const char *label = NULL;
    uint8_t address[6] = {0};
    uint32_t mtu = 0;
    for (struct rtattr *a = IFLA_RTA(link); RTA_OK(a, left); a = RTA_NEXT(a, left)) {
        if (a->rta_type == IFLA_IFNAME) {
            CHECK(memchr(RTA_DATA(a), 0, RTA_PAYLOAD(a)) != NULL);
            label = RTA_DATA(a);
        } else if (a->rta_type == IFLA_ADDRESS && RTA_PAYLOAD(a) == sizeof(address)) {
            memcpy(address, RTA_DATA(a), sizeof(address));
        } else if (a->rta_type == IFLA_MTU) {
            CHECK(RTA_PAYLOAD(a) == sizeof(mtu));
            memcpy(&mtu, RTA_DATA(a), sizeof(mtu));
        }
    }
    CHECK(left == 0 && label != NULL);
    if (strcmp(label, name) != 0) {
        CHECK(strcmp(label, "lo") == 0);
        return 0;
    }
    CHECK(link->ifi_index == index_tap && link->ifi_type == 1);
    CHECK(!!(link->ifi_flags & IFF_UP) == configured);
    CHECK(!(address[0] & 1) && memcmp(address, (uint8_t[6]){0}, 6) != 0);
    if (!configured) {
        memcpy(mac, address, sizeof(mac));
    } else {
        CHECK(mtu == 1400 && memcmp(mac, address, sizeof(mac)) == 0);
    }
    return 1;
}

static int addr_record(struct nlmsghdr *h)
{
    CHECK(h->nlmsg_len >= NLMSG_LENGTH(sizeof(struct ifaddrmsg)));
    struct ifaddrmsg *addr = NLMSG_DATA(h);
    CHECK(addr->ifa_family == AF_INET);
    if (addr->ifa_index != (unsigned)index_tap)
        return 0;
    CHECK(addr->ifa_prefixlen == 24);
    int left = IFA_PAYLOAD(h), found = 0;
    for (struct rtattr *a = IFA_RTA(addr); RTA_OK(a, left); a = RTA_NEXT(a, left)) {
        if (a->rta_type == IFA_LOCAL || a->rta_type == IFA_ADDRESS) {
            CHECK(RTA_PAYLOAD(a) == sizeof(ip) && memcmp(RTA_DATA(a), ip, sizeof(ip)) == 0);
            found |= a->rta_type == IFA_LOCAL ? 1 : 2;
        }
    }
    CHECK(left == 0 && found == 3);
    return 1;
}

/* NLMSG_DONE can share the data datagram or arrive in a later one. */
static void dump(int fd, int type, int expected, int configured)
{
    static uint32_t seq;
    struct {
        struct nlmsghdr h;
        union { struct ifinfomsg link; struct ifaddrmsg addr; } body;
    } req = {0};
    req.h.nlmsg_type = type;
    req.h.nlmsg_seq = ++seq;
    req.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    if (type == RTM_GETLINK) {
        req.h.nlmsg_len = NLMSG_LENGTH(sizeof(req.body.link));
    } else {
        req.h.nlmsg_len = NLMSG_LENGTH(sizeof(req.body.addr));
        req.body.addr.ifa_family = AF_INET;
    }
    struct sockaddr_nl kernel = {.nl_family = AF_NETLINK};
    CHECK(sendto(fd, &req, req.h.nlmsg_len, 0, (void *)&kernel, sizeof(kernel)) == req.h.nlmsg_len);
    int matches = 0, links = 0;
    for (int batch = 0; batch < 16; ++batch) {
        _Alignas(struct nlmsghdr) unsigned char bytes[32768];
        readable(fd);
        ssize_t received = recv(fd, bytes, sizeof(bytes), MSG_TRUNC);
        CHECK(received > 0 && (size_t)received <= sizeof(bytes));
        unsigned left = received;
        for (struct nlmsghdr *h = (void *)bytes; NLMSG_OK(h, left); h = NLMSG_NEXT(h, left)) {
            CHECK(h->nlmsg_seq == seq && (h->nlmsg_flags & NLM_F_MULTI));
            CHECK(!(h->nlmsg_flags & NLM_F_DUMP_INTR));
            CHECK(NLMSG_ALIGN(h->nlmsg_len) <= left);
            if (h->nlmsg_type == NLMSG_DONE) {
                int result;
                CHECK(h->nlmsg_len >= NLMSG_LENGTH(sizeof(result)));
                memcpy(&result, NLMSG_DATA(h), sizeof(result));
                CHECK(result == 0 && NLMSG_ALIGN(h->nlmsg_len) == left);
                CHECK(matches == expected);
                if (type == RTM_GETLINK)
                    CHECK(links == expected + 1);
                return;
            }
            if (type == RTM_GETLINK) {
                CHECK(h->nlmsg_type == RTM_NEWLINK);
                matches += link_record(h, configured);
                ++links;
            } else {
                CHECK(h->nlmsg_type == RTM_NEWADDR);
                matches += addr_record(h);
            }
        }
        CHECK(left == 0);
    }
    CHECK(0 && "missing NLMSG_DONE");
}

static void check_packet_permission(void)
{
    struct __user_cap_header_struct hdr = {.version = _LINUX_CAPABILITY_VERSION_3};
    struct __user_cap_data_struct caps[2];
    CHECK(syscall(SYS_capget, &hdr, caps) == 0);
    unsigned bit = 1u << CAP_NET_RAW;
    CHECK(caps[0].effective & bit);
    caps[0].effective &= ~bit;
    CHECK(syscall(SYS_capset, &hdr, caps) == 0);
    CHECK(socket(AF_PACKET, SOCK_RAW, htons(ETH_P_ARP)) == -1 && errno == EPERM);
    CHECK(socket(AF_PACKET, SOCK_STREAM, 0) == -1 && errno == EPERM);
    caps[0].effective |= bit;
    CHECK(syscall(SYS_capset, &hdr, caps) == 0);
    CHECK(socket(AF_PACKET, SOCK_STREAM, 0) == -1 && errno == ESOCKTNOSUPPORT);
}

static void arp_exchange(int tap)
{
    int packet = socket(AF_PACKET, SOCK_RAW, htons(ETH_P_ARP));
    struct sockaddr_ll bound = {.sll_family = AF_PACKET, .sll_protocol = htons(ETH_P_ARP),
                                .sll_ifindex = index_tap};
    CHECK(packet >= 0 && bind(packet, (void *)&bound, sizeof(bound)) == 0);
    uint8_t request[42] = {0};
    memset(request, 0xff, 6);
    memcpy(request + 6, peer_mac, 6);
    memcpy(request + 12, (uint8_t[]){8, 6, 0, 1, 8, 0, 6, 4, 0, 1}, 10);
    memcpy(request + 22, peer_mac, 6);
    memcpy(request + 28, peer_ip, 4);
    memcpy(request + 38, ip, 4);
    CHECK(write(tap, request, sizeof(request)) == sizeof(request));

    uint8_t frame[2048];
    struct sockaddr_ll from = {0};
    socklen_t len = sizeof(from);
    readable(packet);
    CHECK(recvfrom(packet, frame, sizeof(frame), 0, (void *)&from, &len) == sizeof(request));
    CHECK(memcmp(frame, request, sizeof(request)) == 0);
    CHECK(from.sll_ifindex == index_tap && from.sll_protocol == htons(ETH_P_ARP));
    CHECK(from.sll_halen == 6 && memcmp(from.sll_addr, peer_mac, 6) == 0);
    CHECK(close(packet) == 0);

    /* Linux can send unrelated IPv6 neighbor discovery on a newly raised TAP. */
    for (int i = 0; i < 16; ++i) {
        readable(tap);
        ssize_t n = read(tap, frame, sizeof(frame));
        CHECK(n >= 14);
        if (frame[12] != 8 || frame[13] != 6)
            continue;
        CHECK(n >= 42 && !memcmp(frame, peer_mac, 6) && !memcmp(frame + 6, mac, 6));
        CHECK(!memcmp(frame + 14, (uint8_t[]){0, 1, 8, 0, 6, 4, 0, 2}, 8));
        CHECK(!memcmp(frame + 22, mac, 6) && !memcmp(frame + 28, ip, 4));
        CHECK(!memcmp(frame + 32, peer_mac, 6) && !memcmp(frame + 38, peer_ip, 4));
        return;
    }
    CHECK(0 && "missing ARP reply");
}

int main(void)
{
    CHECK(unshare(CLONE_NEWNET) == 0);
    int nl = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    struct sockaddr_nl local = {.nl_family = AF_NETLINK};
    CHECK(nl >= 0 && bind(nl, (void *)&local, sizeof(local)) == 0);
    dump(nl, RTM_GETLINK, 0, 0);
    int control = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(control >= 0);
    int tap = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
    struct ifreq ifr = {.ifr_name = "tapprobe0"};
    ifr.ifr_flags = IFF_TAP | IFF_NO_PI;
    CHECK(tap >= 0 && ioctl(tap, TUNSETIFF, &ifr) == 0);
    CHECK(ioctl(tap, TUNGETIFF, &ifr) == 0 && !strcmp(ifr.ifr_name, name));
    CHECK((ifr.ifr_flags & (IFF_TAP | IFF_NO_PI)) == (IFF_TAP | IFF_NO_PI));
    CHECK(ioctl(control, SIOCGIFINDEX, &ifr) == 0);
    index_tap = ifr.ifr_ifindex;
    CHECK(index_tap > 0);
    dump(nl, RTM_GETLINK, 1, 0);
    dump(nl, RTM_GETADDR, 0, 0);
    ifr.ifr_mtu = 1400;
    CHECK(ioctl(control, SIOCSIFMTU, &ifr) == 0);
    struct sockaddr_in addr = {.sin_family = AF_INET};
    memcpy(&addr.sin_addr, ip, sizeof(ip));
    memcpy(&ifr.ifr_addr, &addr, sizeof(addr));
    CHECK(ioctl(control, SIOCSIFADDR, &ifr) == 0);
    addr.sin_addr.s_addr = htonl(0xffffff00u);
    memcpy(&ifr.ifr_netmask, &addr, sizeof(addr));
    CHECK(ioctl(control, SIOCSIFNETMASK, &ifr) == 0);
    CHECK(ioctl(control, SIOCGIFFLAGS, &ifr) == 0);
    ifr.ifr_flags |= IFF_UP;
    CHECK(ioctl(control, SIOCSIFFLAGS, &ifr) == 0);
    dump(nl, RTM_GETLINK, 1, 1);
    dump(nl, RTM_GETADDR, 1, 1);
    check_packet_permission();
    arp_exchange(tap);
    CHECK(close(tap) == 0);
    dump(nl, RTM_GETLINK, 0, 0);
    dump(nl, RTM_GETADDR, 0, 0);
    CHECK(ioctl(control, SIOCGIFINDEX, &ifr) == -1 && errno == ENODEV);
    CHECK(close(control) == 0);
    CHECK(close(nl) == 0);
    puts("link-control PASS");
    return 0;
}
