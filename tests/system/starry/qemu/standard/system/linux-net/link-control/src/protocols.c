// SPDX-License-Identifier: MIT
#include "control.h"

static struct sockaddr_nl address(int fd)
{
    struct sockaddr_nl a;
    socklen_t len = sizeof(a);
    CHECK(getsockname(fd, (void *)&a, &len) == 0 && len == sizeof(a));
    CHECK(a.nl_family == AF_NETLINK);
    return a;
}

static int bound(int protocol, unsigned groups)
{
    struct sockaddr_nl a = {.nl_family = AF_NETLINK, .nl_groups = groups};
    int fd = socket(AF_NETLINK, SOCK_RAW, protocol);
    CHECK(fd >= 0 && bind(fd, (void *)&a, sizeof(a)) == 0);
    return fd;
}

static void ports(int protocol)
{
    int a = bound(protocol, 0), b = bound(protocol, 0);
    struct sockaddr_nl first = address(a), other = address(b);
    CHECK(first.nl_pid && other.nl_pid && first.nl_pid != other.nl_pid);
    int dup = socket(AF_NETLINK, SOCK_RAW, protocol);
    CHECK(dup >= 0 && bind(dup, (void *)&first, sizeof(first)) == -1 && errno == EADDRINUSE);
    CHECK(close(a) == 0 && bind(dup, (void *)&first, sizeof(first)) == 0);
    CHECK(close(dup) == 0 && close(b) == 0);
}

static void automatic_ports(void)
{
    struct nlmsghdr noop = {.nlmsg_len = NLMSG_HDRLEN, .nlmsg_type = NLMSG_NOOP,
                            .nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK};
    int first = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    int other = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    CHECK(first >= 0 && other >= 0);
    CHECK(write(first, &noop, sizeof(noop)) == sizeof(noop));
    CHECK(write(other, &noop, sizeof(noop)) == sizeof(noop));
    struct sockaddr_nl a = address(first), b = address(other);
    CHECK(a.nl_pid == (uint32_t)getpid() && (int32_t)b.nl_pid < -4096);
    int duplicate = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    CHECK(duplicate >= 0 && bind(duplicate, (void *)&b, sizeof(b)) == -1 && errno == EADDRINUSE);
    CHECK(close(duplicate) == 0 && close(other) == 0 && close(first) == 0);
}

static void memberships(void)
{
    int fd = bound(NETLINK_ROUTE, 1), high = 33, low = 1;
    CHECK(setsockopt(fd, SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, &high, sizeof(high)) == 0);
    for (int i = 0; i < 2; ++i) {
        uint32_t bits[2] = {0};
        socklen_t n = sizeof(bits);
        CHECK(getsockopt(fd, SOL_NETLINK, NETLINK_LIST_MEMBERSHIPS, bits, &n) == 0);
        CHECK(n == sizeof(bits) && bits[0] == (unsigned)!i && bits[1] == 1);
        CHECK(address(fd).nl_groups == bits[0]);
        if (!i) CHECK(setsockopt(fd, SOL_NETLINK, NETLINK_DROP_MEMBERSHIP, &low, sizeof(low)) == 0);
    }
    struct sockaddr_nl same = address(fd);
    same.nl_groups = 2;
    CHECK(bind(fd, (void *)&same, sizeof(same)) == 0);
    uint32_t bits[2] = {0};
    socklen_t n = sizeof(bits);
    CHECK(getsockopt(fd, SOL_NETLINK, NETLINK_LIST_MEMBERSHIPS, bits, &n) == 0);
    CHECK(n == sizeof(bits) && bits[0] == 2 && bits[1] == 1);
    CHECK(close(fd) == 0);
}

static void events(void)
{
    int tx = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    int rx = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    int group = 2;
    CHECK(tx >= 0 && rx >= 0);
    CHECK(setsockopt(tx, SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, &group, sizeof(group)) == 0);
    CHECK(setsockopt(rx, SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, &group, sizeof(group)) == 0);
    CHECK(address(rx).nl_groups == 2 && address(rx).nl_pid == 0);
    struct sockaddr_nl dest = {.nl_family = AF_NETLINK, .nl_groups = 2};
    char data[] = "change@/devices/virtual/net/tapprobe0", out[sizeof(data)];
    CHECK(sendto(tx, data, sizeof(data), 0, (void *)&dest, sizeof(dest)) == sizeof(data));
    CHECK(address(tx).nl_pid && address(tx).nl_groups == 2);
    CHECK(recv(rx, out, sizeof(out), MSG_DONTWAIT) == -1 && errno == EAGAIN);
    int direct = bound(NETLINK_KOBJECT_UEVENT, 2);
    dest.nl_pid = address(direct).nl_pid;
    CHECK(sendto(tx, data, sizeof(data), 0, (void *)&dest, sizeof(dest)) == sizeof(data));
    int receivers[] = {direct, rx};
    for (int i = 0; i < 2; ++i) {
        struct sockaddr_nl source;
        socklen_t n = sizeof(source);
        int fd = receivers[i];
        readable(fd);
        CHECK(recvfrom(fd, out, sizeof(out), 0, (void *)&source, &n) == sizeof(data));
        CHECK(n == sizeof(source) && source.nl_pid == address(tx).nl_pid && source.nl_groups == 2);
        CHECK(!memcmp(data, out, sizeof(data)));
        CHECK(recv(fd, out, sizeof(out), MSG_DONTWAIT) == -1 && errno == EAGAIN);
    }
    dest.nl_pid = 0;
    CHECK(sendto(rx, data, sizeof(data), 0, (void *)&dest, sizeof(dest)) == sizeof(data));
    readable(tx);
    CHECK(recv(tx, out, sizeof(out), 0) == sizeof(data) && !memcmp(data, out, sizeof(data)));
    CHECK(close(direct) == 0 && close(tx) == 0 && close(rx) == 0);
}

static void controller(void)
{
    int fd = socket(AF_NETLINK, SOCK_DGRAM, NETLINK_GENERIC);
    struct sockaddr_nl a = {.nl_family = AF_NETLINK};
    CHECK(fd >= 0 && bind(fd, (void *)&a, sizeof(a)) == 0);
    struct {
        struct nlmsghdr h;
        struct genlmsghdr gen;
        struct nlattr attr;
        char name[16];
    } query = {
        .h = {.nlmsg_type = GENL_ID_CTRL, .nlmsg_seq = 51, .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP,
              .nlmsg_len = NLMSG_LENGTH(GENL_HDRLEN)},
        .gen = {.cmd = CTRL_CMD_GETFAMILY, .version = 1},
        .attr = {.nla_type = CTRL_ATTR_FAMILY_NAME, .nla_len = NLA_HDRLEN + sizeof("tgos-missing")},
        .name = "tgos-missing"
    };
    CHECK(write(fd, &query, query.h.nlmsg_len) == query.h.nlmsg_len);
    int ctrl = 0, done = 0;
    _Alignas(struct nlmsghdr) char bytes[32768];
    while (!done) {
        readable(fd);
        ssize_t n = recv(fd, bytes, sizeof(bytes), MSG_TRUNC);
        CHECK(n > 0 && (size_t)n <= sizeof(bytes));
        unsigned left = n;
        for (struct nlmsghdr *h = (void *)bytes; NLMSG_OK(h, left); h = NLMSG_NEXT(h, left)) {
            CHECK(h->nlmsg_seq == 51 && NLMSG_ALIGN(h->nlmsg_len) <= left);
            CHECK(h->nlmsg_flags & NLM_F_MULTI);
            if (h->nlmsg_type == NLMSG_DONE) {
                CHECK(left == NLMSG_ALIGN(h->nlmsg_len));
                done = 1;
                break;
            }
            CHECK(h->nlmsg_type == GENL_ID_CTRL && h->nlmsg_len >= NLMSG_LENGTH(GENL_HDRLEN));
            struct genlmsghdr *g = NLMSG_DATA(h);
            CHECK(g->cmd == CTRL_CMD_NEWFAMILY);
            int remaining = NLMSG_PAYLOAD(h, GENL_HDRLEN);
            struct rtattr *r = (void *)((char *)g + GENL_HDRLEN);
            for (; RTA_OK(r, remaining); r = RTA_NEXT(r, remaining))
                if (r->rta_type == CTRL_ATTR_FAMILY_NAME && RTA_PAYLOAD(r) == sizeof("nlctrl")
                    && !memcmp(RTA_DATA(r), "nlctrl", sizeof("nlctrl"))) ++ctrl;
            CHECK(remaining == 0);
        }
        CHECK(done || !left);
    }
    CHECK(ctrl == 1);
    query.h.nlmsg_seq++;
    query.h.nlmsg_flags = NLM_F_REQUEST;
    query.h.nlmsg_len += NLA_ALIGN(query.attr.nla_len);
    CHECK(write(fd, &query, query.h.nlmsg_len) == query.h.nlmsg_len);
    readable(fd);
    CHECK(read(fd, bytes, sizeof(bytes)) >= (ssize_t)NLMSG_LENGTH(sizeof(struct nlmsgerr)));
    struct nlmsghdr *error = (void *)bytes;
    CHECK(error->nlmsg_type == NLMSG_ERROR && error->nlmsg_seq == 52);
    CHECK(((struct nlmsgerr *)NLMSG_DATA(error))->error == -ENOENT);
    CHECK(close(fd) == 0);
}

void check_protocols(void)
{
    automatic_ports();
    ports(NETLINK_ROUTE);
    ports(NETLINK_GENERIC);
    ports(NETLINK_KOBJECT_UEVENT);
    memberships();
    events();
    controller();
}

void check_ping(int control)
{
    struct ifreq lo = {.ifr_name = "lo"};
    CHECK(ioctl(control, SIOCGIFTXQLEN, &lo) == 0 && lo.ifr_qlen >= 0);
    CHECK(ioctl(control, SIOCGIFFLAGS, &lo) == 0);
    lo.ifr_flags |= IFF_UP;
    CHECK(ioctl(control, SIOCSIFFLAGS, &lo) == 0);
    int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    if (fd < 0 && errno == EACCES) {
        /* Linux defaults to an empty ping group range in a new netns. */
        int range = open("/proc/sys/net/ipv4/ping_group_range", O_WRONLY);
        CHECK(range >= 0 && write(range, "0 0\n", 4) == 4 && close(range) == 0);
        fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    }
    int type, one = 1;
    socklen_t len = sizeof(type);
    CHECK(fd >= 0 && getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &len) == 0 && type == SOCK_DGRAM);
    CHECK(setsockopt(fd, IPPROTO_IP, IP_RECVTTL, &one, sizeof(one)) == 0);
    struct sockaddr_in dst = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(0x7f000002)};
    uint8_t request[] = {8,0,0,0,0,1,0,42,0xaa,0xbb,0xcc,0xdd}, reply[sizeof(request)];
    unsigned sum = 0;
    for (unsigned i = 0; i < sizeof(request); i += 2)
        sum += (request[i] << 8) | request[i+1];
    while (sum >> 16) sum = (sum & 0xffff) + (sum >> 16);
    request[2] = (uint8_t)(~sum >> 8);
    request[3] = (uint8_t)~sum;
    CHECK(sendto(fd, request, sizeof(request), 0, (void *)&dst, sizeof(dst)) == sizeof(request));
    readable(fd);
    struct sockaddr_in src;
    struct iovec vec = {reply, sizeof(reply)};
    _Alignas(struct cmsghdr) char cbuf[CMSG_SPACE(sizeof(int))];
    struct msghdr m = {.msg_name = &src, .msg_namelen = sizeof(src), .msg_iov = &vec,
                       .msg_iovlen = 1, .msg_control = cbuf, .msg_controllen = sizeof(cbuf)};
    CHECK(recvmsg(fd, &m, 0) == sizeof(reply) && !reply[0] && !reply[1]);
    CHECK(!memcmp(request + 6, reply + 6, sizeof(request)-6));
    CHECK(src.sin_family == AF_INET && src.sin_addr.s_addr == dst.sin_addr.s_addr);
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    CHECK(c && c->cmsg_level == IPPROTO_IP && c->cmsg_type == IP_TTL && c->cmsg_len == CMSG_LEN(sizeof(int)));
    int ttl;
    memcpy(&ttl, CMSG_DATA(c), sizeof(ttl));
    CHECK(ttl >= 1 && ttl <= 255 && close(fd) == 0);
}
