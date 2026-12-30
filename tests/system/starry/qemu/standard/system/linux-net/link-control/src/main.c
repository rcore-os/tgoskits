// SPDX-License-Identifier: MIT
// An isolated TAP peer exercises rtnetlink, raw ingress and ARP egress.
#include "control.h"
#include "../../include/wait_state.h"
#include <sys/uio.h>

static const char name[] = "tapprobe0";
static const uint8_t ip[] = {192, 0, 2, 1};
static const uint8_t peer_ip[] = {192, 0, 2, 9};
static const uint8_t peer_mac[] = {2, 0x45, 0x23, 0xab, 0xcd, 9};
static uint8_t mac[6];
static int index_tap;

static int link_record(struct nlmsghdr *h, int configured)
{
    CHECK(h->nlmsg_len >= NLMSG_LENGTH(sizeof(struct ifinfomsg)));
    struct ifinfomsg *link = NLMSG_DATA(h);
    int left = IFLA_PAYLOAD(h);
    const char *label = NULL;
    uint8_t address[6] = {0};
    uint32_t mtu = 0;
    int qdisc = 0, txqlen = 0;
    for (struct rtattr *a = IFLA_RTA(link); RTA_OK(a, left); a = RTA_NEXT(a, left)) {
        if (a->rta_type == IFLA_IFNAME) {
            CHECK(memchr(RTA_DATA(a), 0, RTA_PAYLOAD(a)) != NULL);
            label = RTA_DATA(a);
        } else if (a->rta_type == IFLA_ADDRESS && RTA_PAYLOAD(a) == sizeof(address)) {
            memcpy(address, RTA_DATA(a), sizeof(address));
        } else if (a->rta_type == IFLA_QDISC) {
            CHECK(RTA_PAYLOAD(a) > 1 && ((char *)RTA_DATA(a))[RTA_PAYLOAD(a)-1] == 0);
            qdisc = 1;
        } else if (a->rta_type == IFLA_TXQLEN) {
            CHECK(RTA_PAYLOAD(a) == sizeof(uint32_t));
            txqlen = 1;
        } else if (a->rta_type == IFLA_MTU) {
            CHECK(RTA_PAYLOAD(a) == sizeof(mtu));
            memcpy(&mtu, RTA_DATA(a), sizeof(mtu));
        }
    }
    CHECK(left == 0 && label != NULL && qdisc && txqlen);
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
    struct sockaddr_nl owner;
    socklen_t len = sizeof(owner);
    CHECK(getsockname(fd, (void *)&owner, &len) == 0 && owner.nl_pid);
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
            CHECK(h->nlmsg_pid == owner.nl_pid);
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

static void check_arp_at(const char *path, int expected)
{
    FILE *f = fopen(path, "r");
    char line[512], address[64], hw[64], mask[64], dev[64], extra;
    unsigned type, flags;
    CHECK(f && fgets(line, sizeof(line), f));
    CHECK(strstr(line, "IP address") && strstr(line, "HW type") &&
          strstr(line, "HW address") && strstr(line, "Device"));
    int found = 0;
    while (fgets(line, sizeof(line), f)) {
        CHECK(expected);
        CHECK(sscanf(line, "%63s %x %x %63s %63s %63s %c",
                     address, &type, &flags, hw, mask, dev, &extra) == 6);
        CHECK(!strcmp(dev, name));
        if (strcmp(address, "192.0.2.9")) continue;
        CHECK(type == 1 && (flags & 2) && !strcmp(hw, "02:45:23:ab:cd:09"));
        ++found;
    }
    CHECK(!ferror(f) && fclose(f) == 0 && found == expected);
}

static void check_arp(int expected)
{
    check_arp_at("/proc/net/arp", expected);
}

static void check_dev(FILE *file, int present)
{
    char line[512];
    int loopback = 0, tap = 0;
    CHECK(file);
    while (fgets(line, sizeof(line), file)) {
        char *colon = strchr(line, ':');
        if (!colon) continue;
        *colon = 0;
        const char *iface = line + strspn(line, " \t");
        loopback |= !strcmp(iface, "lo");
        tap |= !strcmp(iface, name);
    }
    CHECK(!ferror(file) && loopback && tap == present);
    CHECK(fclose(file) == 0);
}

static void check_proc_net(FILE *original)
{
    char link[32], parent[64], line[512];
    CHECK(syscall(SYS_readlinkat, AT_FDCWD, "/proc/net", link, sizeof(link)) == 8 &&
          !memcmp(link, "self/net", 8));
#ifdef SYS_readlink
    memset(link, 0, sizeof(link));
    CHECK(syscall(SYS_readlink, "/proc/net", link, sizeof(link)) == 8 &&
          !memcmp(link, "self/net", 8));
#endif
    // The old descriptor has not been read yet. Only a fresh lookup follows unshare.
    check_dev(original, 1);
    check_dev(fopen("/proc/net/dev", "r"), 0);
    snprintf(parent, sizeof(parent), "/proc/%d/net/dev", getppid());
    check_dev(fopen(parent, "r"), 1);
    snprintf(parent, sizeof(parent), "/proc/%d/net/arp", getppid());
    check_arp_at(parent, 1);
    check_arp(0);
    FILE *snmp = fopen("/proc/net/snmp", "r");
    int tcp = 0, udp = 0;
    CHECK(snmp);
    while (fgets(line, sizeof(line), snmp)) {
        tcp |= !strncmp(line, "Tcp:", 4);
        udp |= !strncmp(line, "Udp:", 4);
    }
    CHECK(!ferror(snmp) && tcp && udp && fclose(snmp) == 0);
}

static void arp_exchange(int nl, int tap)
{
    int packet = socket(AF_PACKET, SOCK_RAW, htons(ETH_P_ARP));
    struct sockaddr_ll bound = {.sll_family = AF_PACKET, .sll_protocol = htons(ETH_P_ARP),
                                .sll_ifindex = index_tap};
    CHECK(packet >= 0 && bind(packet, (void *)&bound, sizeof(bound)) == 0);
    check_message_faults(nl, packet);
    int cooked = socket(AF_PACKET, SOCK_DGRAM, htons(ETH_P_ARP));
    CHECK(cooked >= 0 && bind(cooked, (void *)&bound, sizeof(bound)) == 0);
    struct sockaddr_ll self;
    socklen_t size = sizeof(self);
    CHECK(getsockname(cooked, (void *)&self, &size) == 0);
    CHECK(self.sll_ifindex == index_tap && self.sll_hatype == 1 && self.sll_halen == 6);
    CHECK(!memcmp(self.sll_addr, mac, 6));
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
    readable(cooked);
    struct iovec vec[] = {{frame, sizeof(frame)}, {frame, sizeof(frame)}};
    struct mmsghdr batch[2] = {0};
    for (int i = 0; i < 2; ++i) {
        batch[i].msg_hdr.msg_iov = &vec[i];
        batch[i].msg_hdr.msg_iovlen = 1;
    }
    CHECK(recvmmsg(cooked, batch, 2, MSG_WAITFORONE, NULL) == 1);
    CHECK(batch[0].msg_len == 28 && !memcmp(frame, request + 14, 28));
    /* A cooked send must prepend exactly one Ethernet header. */
    struct sockaddr_ll destination = bound;
    destination.sll_halen = 6;
    memset(destination.sll_addr, 0xff, 6);
    uint8_t outbound[28];
    memcpy(outbound, request + 14, 28);
    memcpy(outbound + 8, mac, 6);
    memcpy(outbound + 14, ip, 4);
    memcpy(outbound + 24, peer_ip, 4);
    CHECK(sendto(cooked, outbound, 28, 0, (void *)&destination, sizeof(destination)) == 28);
    CHECK(close(cooked) == 0);
    int sent = 0, replied = 0;

    /* Linux can send unrelated IPv6 neighbor discovery on a newly raised TAP. */
    for (int i = 0; i < 16; ++i) {
        readable(tap);
        ssize_t n = read(tap, frame, sizeof(frame));
        CHECK(n >= 14);
        if (frame[12] != 8 || frame[13] != 6)
            continue;
        CHECK(n >= 42 && !memcmp(frame + 6, mac, 6));
        if (!memcmp(frame + 14, outbound, sizeof(outbound))) {
            CHECK(!memcmp(frame, request, 6) && !sent);
            sent = 1;
            if (replied) return;
            continue;
        }
        if (frame[21] != 2) continue;
        CHECK(!memcmp(frame, peer_mac, 6) && !replied);
        CHECK(!memcmp(frame + 14, (uint8_t[]){0, 1, 8, 0, 6, 4, 0, 2}, 8));
        CHECK(!memcmp(frame + 22, mac, 6) && !memcmp(frame + 28, ip, 4));
        CHECK(!memcmp(frame + 32, peer_mac, 6) && !memcmp(frame + 38, peer_ip, 4));
        replied = 1;
        if (sent) return;
    }
    CHECK(0 && "missing ARP request or reply");
}

/* Exercise a socket obtained after unshare, distinct from inherited fds. */
static int pass_route(int channel, int outgoing)
{
    char token = 'R';
    struct iovec iov = {&token, 1};
    _Alignas(struct cmsghdr) char bytes[CMSG_SPACE(sizeof(int))] = {0};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1,
                         .msg_control = bytes, .msg_controllen = sizeof(bytes)};
    if (outgoing >= 0) {
        struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
        c->cmsg_level = SOL_SOCKET;
        c->cmsg_type = SCM_RIGHTS;
        c->cmsg_len = CMSG_LEN(sizeof(int));
        memcpy(CMSG_DATA(c), &outgoing, sizeof(int));
        CHECK(sendmsg(channel, &msg, 0) == 1);
        return 0;
    }
    readable(channel);
    CHECK(recvmsg(channel, &msg, 0) == 1 && !(msg.msg_flags & MSG_CTRUNC));
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    CHECK(c && c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS);
    CHECK(c->cmsg_len == CMSG_LEN(sizeof(int)));
    int received;
    memcpy(&received, CMSG_DATA(c), sizeof(int));
    CHECK(received >= 0);
    return received;
}

static void tun_channels(int control, unsigned active)
{
    struct ifreq req = {.ifr_name = "tn0"};
    uint32_t query[9] = {0x3c};
    req.ifr_data = (void *)query;
    CHECK(ioctl(control, 0x8946, &req) == 0);
    CHECK(query[4] == 256 && query[8] == active);
    CHECK(!(query[1] | query[2] | query[3] | query[5] | query[6] | query[7]));
}

static void tun_queue(int fd, short change)
{
    struct ifreq req = {.ifr_flags = change};
    CHECK(ioctl(fd, TUNSETQUEUE, &req) == 0);
    CHECK(ioctl(fd, TUNSETQUEUE, &req) == -1 && errno == EINVAL);
    CHECK(ioctl(fd, TUNGETIFF, &req) == 0);
    CHECK((req.ifr_flags & IFF_MULTI_QUEUE) &&
          !!(req.ifr_flags & IFF_DETACH_QUEUE) == (change == IFF_DETACH_QUEUE));
}

static void tun_reply(int queue, int tx, unsigned char *packet, size_t n, int positioned)
{
    // Swap both endpoints. The IPv4 and UDP checksum sums are unchanged.
    unsigned char tmp[4], body[1500];
    memcpy(tmp, packet + 12, 4);
    memcpy(packet + 12, packet + 16, 4);
    memcpy(packet + 16, tmp, 4);
    memcpy(tmp, packet + 20, 2);
    memcpy(packet + 20, packet + 22, 2);
    memcpy(packet + 22, tmp, 2);
    // The first range ends inside the IP header. No range is a valid frame by itself.
    struct iovec parts[] = {{packet, 3}, {packet + 3, 25}, {packet + 28, n - 28}};
    ssize_t written = positioned ? syscall(SYS_pwritev2, queue, parts, 3, -1L, -1L, 0)
                                 : writev(queue, parts, 3);
    CHECK(written == (ssize_t)n);
    readable(tx);
    CHECK(recv(tx, body, sizeof(body), 0) == (ssize_t)n - 28);
    CHECK(!memcmp(body, packet + 28, n - 28));
}

static void tun_read(int fd, unsigned char *packet, const unsigned char *payload)
{
    for (;;) {
        readable(fd);
        ssize_t n = read(fd, packet, 1500);
        CHECK(n > 0);
        if ((packet[0] >> 4) == 6)
            continue;
        CHECK(n == 1280 && packet[0] == 0x45 && packet[9] == IPPROTO_UDP);
        CHECK(!memcmp(packet + 16, (unsigned char[]){198, 51, 100, 2}, 4));
        CHECK(!memcmp(packet + 28, payload, 1252));
        return;
    }
}

// A layer-3 queue must survive dup and persistent detach, and egress must
// respect the configured MTU without inserting an Ethernet or PI header.
static int bind_queue(int fd)
{
    struct ifreq req = {.ifr_name = "tn0", .ifr_flags = IFF_TUN | IFF_NO_PI | IFF_MULTI_QUEUE};
    if (ioctl(fd, TUNSETIFF, &req) == 0)
        return 1;
    CHECK(errno == EEXIST);
    return 0;
}

static void tun_shared_open(int control)
{
    int fd = open("/dev/net/tun", O_RDWR);
    int ready[2], start[2];
    CHECK(fd >= 0 && pipe(ready) == 0 && pipe(start) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    char token = 1;
    if (!child) {
        CHECK(close(ready[0]) == 0 && close(start[1]) == 0);
        CHECK(write(ready[1], &token, 1) == 1 && read(start[0], &token, 1) == 1);
        _exit(bind_queue(fd) ? 2 : 0);
    }
    CHECK(close(ready[1]) == 0 && close(start[0]) == 0);
    CHECK(read(ready[0], &token, 1) == 1 && write(start[1], &token, 1) == 1);
    int won = bind_queue(fd);
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status));
    // Exit 1 is reserved for CHECK failures in the child.
    CHECK(WEXITSTATUS(status) == (won ? 0 : 2));
    CHECK(close(ready[0]) == 0 && close(start[1]) == 0);
    tun_channels(control, 1);
    struct ifreq req = {0};
    CHECK(ioctl(fd, TUNGETIFF, &req) == 0 && !strcmp(req.ifr_name, "tn0"));
    CHECK(close(fd) == 0);
    CHECK(ioctl(control, SIOCGIFINDEX, &req) == -1 && errno == ENODEV);
}

static void delete_tun(int nl, int index)
{
    struct {
        struct nlmsghdr h;
        struct ifinfomsg link;
        struct rtattr attr;
        char device[4];
    } msg = {
        .h = {.nlmsg_type = RTM_DELLINK, .nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK,
              .nlmsg_seq = 90, .nlmsg_len = index ? NLMSG_LENGTH(sizeof(msg.link)) : sizeof(msg)},
        .link = {.ifi_index = index},
        .attr = {.rta_type = IFLA_IFNAME, .rta_len = RTA_LENGTH(sizeof(msg.device))},
        .device = "tn0",
    };
    CHECK(write(nl, &msg, msg.h.nlmsg_len) == msg.h.nlmsg_len);
    struct { struct nlmsghdr h; struct nlmsgerr error; } ack;
    readable(nl);
    CHECK(read(nl, &ack, sizeof(ack)) == sizeof(ack));
    CHECK(ack.h.nlmsg_type == NLMSG_ERROR && ack.h.nlmsg_seq == msg.h.nlmsg_seq && ack.error.error == 0);
    CHECK(ack.h.nlmsg_flags == NLM_F_CAPPED && ack.h.nlmsg_len == sizeof(ack));
    CHECK(!memcmp(&ack.error.msg, &msg.h, sizeof(msg.h)));
}

static void check_deleted_queue(int fd)
{
    struct pollfd p = {.fd = fd, .events = POLLIN | POLLOUT};
    CHECK(poll(&p, 1, 0) == 1 && p.revents == POLLERR);
    struct ifreq req = {0};
    CHECK(ioctl(fd, TUNGETIFF, &req) == -1 && errno == EBADFD);
    CHECK(ioctl(fd, TUNSETPERSIST, 1L) == -1 && errno == EBADFD);
    char byte = 0;
    CHECK(read(fd, &byte, 1) == -1 && errno == EBADFD);
    CHECK(write(fd, &byte, 1) == -1 && errno == EBADFD);
    struct iovec parts[] = {{&byte, 1}, {&byte, 1}};
    CHECK(writev(fd, parts, 2) == -1 && errno == EBADFD);
    req.ifr_flags = IFF_DETACH_QUEUE;
    CHECK(ioctl(fd, TUNSETQUEUE, &req) == -1 && errno == EINVAL);
    req.ifr_flags = IFF_ATTACH_QUEUE;
    CHECK(ioctl(fd, TUNSETQUEUE, &req) == -1 && errno == EINVAL);
}

// A read that already owns the deleted endpoint has a different error
// from a new read on the same file. Neither may consume the new link.
static void tun_waiting_reader(int nl, int control)
{
    int fd = open("/dev/net/tun", O_RDWR);
    CHECK(fd >= 0 && bind_queue(fd));
    CHECK(ioctl(fd, TUNSETPERSIST, 1L) == 0);
    int ready[2];
    CHECK(pipe(ready) == 0);
    pid_t reader = fork();
    CHECK(reader >= 0);
    char byte = 0;
    if (!reader) {
        CHECK(close(ready[0]) == 0);
        struct iovec parts[] = {{&byte, 1}, {&byte, 0}};
        CHECK(write(ready[1], &byte, 1) == 1);
        CHECK(readv(fd, parts, 2) == -1 && errno == EFAULT);
        _exit(0);
    }
    CHECK(close(ready[1]) == 0 && read(ready[0], &byte, 1) == 1);
    CHECK(close(ready[0]) == 0);
    wait_until_sleeping(reader);
    delete_tun(nl, 0);
    CHECK(bind_queue(fd));
    int status;
    CHECK(waitpid(reader, &status, 0) == reader && WIFEXITED(status) && !WEXITSTATUS(status));
    tun_channels(control, 1);
    CHECK(close(fd) == 0);
}

static void tun_delete_lifecycle(int nl, int control)
{
    // Keep one active queue so closing the second cannot delete the link itself.
    for (int reattach = 0; reattach <= 1; ++reattach) {
        for (int close_first = 0; close_first <= 1; ++close_first) {
            int first = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
            int second = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
            CHECK(first >= 0 && second >= 0 && bind_queue(first) && bind_queue(second));
            tun_queue(second, IFF_DETACH_QUEUE);
            if (reattach)
                tun_queue(second, IFF_ATTACH_QUEUE);
            if (close_first)
                CHECK(close(second) == 0);
            tun_channels(control, 1 + (reattach && !close_first));
            struct ifreq req = {.ifr_name = "tn0"};
            CHECK(ioctl(control, SIOCGIFINDEX, &req) == 0 && req.ifr_ifindex > 0);
            delete_tun(nl, reattach ? req.ifr_ifindex : 0);
            CHECK(ioctl(control, SIOCGIFINDEX, &req) == -1 && errno == ENODEV);

            int fresh = open("/dev/net/tun", O_RDWR);
            CHECK(fresh >= 0 && bind_queue(fresh));
            check_deleted_queue(first);
            CHECK(close(first) == 0);
            if (!close_first) {
                check_deleted_queue(second);
                CHECK(bind_queue(second));
                tun_channels(control, 2);
                CHECK(close(second) == 0);
            }
            tun_channels(control, 1);
            CHECK(close(fresh) == 0);
            CHECK(ioctl(control, SIOCGIFINDEX, &req) == -1 && errno == ENODEV);
        }
    }
}

static void tun_lifecycle(int control)
{
    int fd = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
    struct ifreq req = {.ifr_name = "tn%d"};
    CHECK(fd >= 0);
    CHECK(ioctl(fd, TUNGETIFF, &req) == -1 && errno == EBADFD);
    req.ifr_flags = IFF_TUN | IFF_NO_PI | IFF_MULTI_QUEUE;
    CHECK(ioctl(fd, TUNSETIFF, &req) == 0 && !strcmp(req.ifr_name, "tn0"));
    unsigned features;
    CHECK(ioctl(fd, TUNGETFEATURES, &features) == 0 && (features & IFF_MULTI_QUEUE));
    tun_channels(control, 1);
    int copy = dup(fd);
    CHECK(copy >= 0 && close(fd) == 0);
    CHECK(ioctl(copy, TUNGETIFF, &req) == 0 && !strcmp(req.ifr_name, "tn0"));
    CHECK(ioctl(copy, TUNSETPERSIST, 1L) == 0);
    req.ifr_mtu = 1280;
    CHECK(ioctl(control, SIOCSIFMTU, &req) == 0);
    req.ifr_mtu = 67;
    CHECK(ioctl(control, SIOCSIFMTU, &req) == -1 && errno == EINVAL);
    CHECK(close(copy) == 0);
    tun_channels(control, 0);
    CHECK(ioctl(control, SIOCGIFMTU, &req) == 0 && req.ifr_mtu == 1280);

    fd = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
    req.ifr_flags = IFF_TUN | IFF_NO_PI | IFF_MULTI_QUEUE;
    CHECK(fd >= 0 && ioctl(fd, TUNSETIFF, &req) == 0);
    CHECK(ioctl(fd, TUNSETPERSIST, 0L) == 0);
    int other = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
    req.ifr_flags = IFF_TUN | IFF_NO_PI;
    CHECK(other >= 0 && ioctl(other, TUNSETIFF, &req) == -1 && errno == EINVAL);
    req.ifr_flags |= IFF_MULTI_QUEUE;
    CHECK(ioctl(other, TUNSETIFF, &req) == 0);
    tun_channels(control, 2);
    tun_queue(other, IFF_DETACH_QUEUE);
    tun_channels(control, 1);
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(0xc6336401)};
    memcpy(&req.ifr_addr, &addr, sizeof(addr));
    CHECK(ioctl(control, SIOCSIFADDR, &req) == 0);
    addr.sin_addr.s_addr = htonl(0xffffff00u);
    memcpy(&req.ifr_netmask, &addr, sizeof(addr));
    CHECK(ioctl(control, SIOCSIFNETMASK, &req) == 0);
    CHECK(ioctl(control, SIOCGIFFLAGS, &req) == 0);
    req.ifr_flags |= IFF_UP;
    CHECK(ioctl(control, SIOCSIFFLAGS, &req) == 0);
    addr.sin_addr.s_addr = htonl(0xc6336402);
    addr.sin_port = htons(9000);
    unsigned char payload[1252], packet[1500];
    memset(payload, 0x6a, sizeof(payload));
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(tx >= 0 && sendto(tx, payload, sizeof(payload), 0, (void *)&addr, sizeof(addr)) == sizeof(payload));
    tun_read(fd, packet, payload);
    tun_queue(other, IFF_ATTACH_QUEUE);
    tun_channels(control, 2);
    tun_reply(fd, tx, packet, 1280, 0);
    // A second, distinct flow enters on the other queue. Both queues
    // remain active when their respective replies are routed.
    tun_queue(fd, IFF_DETACH_QUEUE);
    addr.sin_port = htons(9001);
    CHECK(sendto(tx, payload, sizeof(payload), 0, (void *)&addr, sizeof(addr)) == sizeof(payload));
    tun_read(other, packet, payload);
    tun_queue(fd, IFF_ATTACH_QUEUE);
    tun_reply(other, tx, packet, 1280, 1);
    CHECK(sendto(tx, payload, sizeof(payload), 0, (void *)&addr, sizeof(addr)) == sizeof(payload));
    tun_read(other, packet, payload);
    CHECK(close(other) == 0);
    tun_channels(control, 1);
    CHECK(sendto(tx, payload, sizeof(payload), 0, (void *)&addr, sizeof(addr)) == sizeof(payload));
    tun_read(fd, packet, payload);
    // Leave a datagram unread. The next attachment must never see it.
    payload[0] = 0x31;
    CHECK(sendto(tx, payload, sizeof(payload), 0, (void *)&addr, sizeof(addr)) == sizeof(payload));
    readable(fd);
    tun_queue(fd, IFF_DETACH_QUEUE);
    tun_channels(control, 0);
    tun_queue(fd, IFF_ATTACH_QUEUE);
    payload[0] = 0x32;
    CHECK(sendto(tx, payload, sizeof(payload), 0, (void *)&addr, sizeof(addr)) == sizeof(payload));
    tun_read(fd, packet, payload);
    tun_queue(fd, IFF_DETACH_QUEUE);
    tun_channels(control, 0);
    CHECK(close(tx) == 0 && close(fd) == 0);
    CHECK(ioctl(control, SIOCGIFINDEX, &req) == -1 && errno == ENODEV);
}

int main(void)
{
    alarm(30);
    CHECK(unshare(CLONE_NEWNET) == 0);
    check_protocols();
    int nl = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    struct sockaddr_nl local = {.nl_family = AF_NETLINK};
    CHECK(nl >= 0 && bind(nl, (void *)&local, sizeof(local)) == 0);
    dump(nl, RTM_GETLINK, 0, 0);
    int control = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(control >= 0);
    check_ping(control);
    tun_lifecycle(control);
    tun_shared_open(control);
    tun_waiting_reader(nl, control);
    tun_delete_lifecycle(nl, control);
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
    // A reused interface index in this netns must not expose root NIC queues.
    uint32_t query[9] = {0x3c};
    ifr.ifr_data = (void *)query;
    CHECK(ioctl(control, 0x8946, &ifr) == 0 && query[4] == 1 && query[8] == 1);
    CHECK(!query[5] && !query[6] && !query[7]);
    query[0] = 0x0a;
    CHECK(ioctl(control, 0x8946, &ifr) == 0 && query[1] == 1);
    check_packet_permission();
    check_arp(0);
    arp_exchange(nl, tap);
    check_arp(1);
    check_routes(nl, tap, index_tap, peer_ip);
    int event = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    CHECK(event >= 0);
    int channel[2];
    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, channel) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        CHECK(close(channel[0]) == 0);
        FILE *original = fopen("/proc/net/dev", "r");
        CHECK(original);
        // Both descriptors keep their original netns across unshare.
        int pending = open("/dev/net/tun", O_RDWR);
        CHECK(pending >= 0);
        CHECK(unshare(CLONE_NEWNET | CLONE_NEWUSER) == 0);
        struct ifreq denied = {.ifr_name = "tn0", .ifr_flags = IFF_TUN | IFF_NO_PI};
        CHECK(ioctl(pending, TUNSETIFF, &denied) == -1 && errno == EPERM);
        CHECK(ioctl(control, SIOCGIFINDEX, &denied) == -1 && errno == ENODEV);
        CHECK(close(pending) == 0);
        ifr.ifr_mtu = 1280;
        CHECK(ioctl(control, SIOCSIFMTU, &ifr) == -1 && errno == EPERM);
        CHECK(ioctl(control, SIOCGIFMTU, &ifr) == 0 && ifr.ifr_mtu == 1400);
        ifr.ifr_flags = 0;
        CHECK(ioctl(control, SIOCSIFFLAGS, &ifr) == -1 && errno == EPERM);
        CHECK(ioctl(control, SIOCGIFFLAGS, &ifr) == 0 && (ifr.ifr_flags & IFF_UP));
        check_proc_net(original);
        struct sockaddr_nl destination = {.nl_family = AF_NETLINK, .nl_pid = 1};
        CHECK(sendto(event, "event", 5, 0, (void *)&destination, sizeof(destination)) == -1 && errno == EPERM);
        check_protocols();
        // The inherited descriptor and a new socket can use the same
        // (protocol, port) in distinct network namespaces.
        struct sockaddr_nl original_port;
        socklen_t original_size = sizeof(original_port);
        CHECK(getsockname(nl, (void *)&original_port, &original_size) == 0);
        int shadow = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
        CHECK(shadow >= 0 && original_port.nl_pid != 0);
        CHECK(bind(shadow, (void *)&original_port, original_size) == 0);
        CHECK(close(shadow) == 0);
        struct ifreq test = {.ifr_name = "tapprobe0"};
        int ipv4 = socket(AF_INET, SOCK_DGRAM, 0);
        CHECK(ipv4 >= 0 && ioctl(ipv4, SIOCGIFINDEX, &test) == -1 && errno == ENODEV);
        CHECK(ioctl(control, SIOCGIFINDEX, &test) == 0 && test.ifr_ifindex == index_tap);
        CHECK(close(ipv4) == 0);
        int fresh = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
        CHECK(fresh >= 0);
        struct sockaddr_nl here = {.nl_family = AF_NETLINK};
        CHECK(bind(fresh, (void *)&here, sizeof(here)) == 0);
        dump(nl, RTM_GETLINK, 1, 1);
        dump(nl, RTM_GETADDR, 1, 1);
        int received = pass_route(channel[1], -1);
        dump(received, RTM_GETLINK, 1, 1);
        dump(received, RTM_GETADDR, 1, 1);
        CHECK(close(received) == 0 && close(channel[1]) == 0);
        dump(fresh, RTM_GETLINK, 0, 0);
        dump(fresh, RTM_GETADDR, 0, 0);
        CHECK(close(fresh) == 0);
        _exit(0);
    }
    CHECK(close(channel[1]) == 0);
    int other = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    CHECK(other >= 0 && bind(other, (void *)&local, sizeof(local)) == 0);
    pass_route(channel[0], other);
    CHECK(close(other) == 0 && close(channel[0]) == 0);
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(close(event) == 0 && close(tap) == 0);
    check_arp(0);
    dump(nl, RTM_GETLINK, 0, 0);
    dump(nl, RTM_GETADDR, 0, 0);
    CHECK(ioctl(control, SIOCGIFINDEX, &ifr) == -1 && errno == ENODEV);
    CHECK(close(control) == 0);
    CHECK(close(nl) == 0);
    puts("link-control PASS");
    return 0;
}
