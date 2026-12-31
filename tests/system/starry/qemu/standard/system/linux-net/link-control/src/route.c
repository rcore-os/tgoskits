// SPDX-License-Identifier: MIT
#include "control.h"
#include <time.h>
#include "../../include/cmsg_next.h"
#include "../../include/wait_state.h"

struct response {
    struct nlmsghdr h;
    struct nlmsgerr error;
    char rest[128];
};

static void request_error(int fd, unsigned seq)
{
    struct {
        struct nlmsghdr h;
        uint8_t family;
    } req = {.h = {.nlmsg_len = NLMSG_LENGTH(1), .nlmsg_type = RTM_GETROUTE,
                   .nlmsg_flags = NLM_F_REQUEST, .nlmsg_seq = seq}};
    CHECK(write(fd, &req, req.h.nlmsg_len) == req.h.nlmsg_len);
}

static void validate(struct response *r, unsigned n, unsigned seq)
{
    CHECK(n >= NLMSG_LENGTH(sizeof(struct nlmsgerr) + 1));
    CHECK(NLMSG_ALIGN(r->h.nlmsg_len) == n && r->h.nlmsg_seq == seq);
    CHECK(r->h.nlmsg_type == NLMSG_ERROR && r->error.error < 0);
    CHECK(r->error.msg.nlmsg_seq == seq && r->error.msg.nlmsg_type == RTM_GETROUTE);
    CHECK(r->error.msg.nlmsg_len == NLMSG_LENGTH(1) && r->rest[0] == AF_UNSPEC);
}

static void metadata(int fd, char *boundary)
{
    int one = 1;
    CHECK(setsockopt(fd, SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)) == 0);
    CHECK(setsockopt(fd, SOL_NETLINK, NETLINK_PKTINFO, &one, sizeof(one)) == 0);
    unsigned char value[4] = {0, 0, 0, 99};
    socklen_t length = 3;
    CHECK(getsockopt(fd, SOL_SOCKET, SO_PASSCRED, value, &length) == 0);
    CHECK(length == 3 && !memcmp(value, &one, 3) && value[3] == 99);
    struct response r;
    struct iovec v = {&r, sizeof(r)};
    _Alignas(struct cmsghdr) char control[CMSG_SPACE(sizeof(struct ucred)) + CMSG_SPACE(4)];
    struct sockaddr_nl sender;
    struct msghdr m = {.msg_name = &sender, .msg_namelen = sizeof(sender),
                       .msg_iov = &v, .msg_iovlen = 1, .msg_control = control,
                       .msg_controllen = sizeof(control)};
    request_error(fd, 70);
    readable(fd);
    pid_t observer = fork();
    CHECK(observer >= 0);
    if (!observer) CHECK(unshare(CLONE_NEWUSER) == 0);
    ssize_t n = recvmsg(fd, &m, MSG_PEEK);
    CHECK(n > 0 && !(m.msg_flags & MSG_CTRUNC));
    validate(&r, n, 70);
    CHECK(sender.nl_family == AF_NETLINK && !sender.nl_pid && !sender.nl_groups);
    int seen = 0;
    for (struct cmsghdr *c = CMSG_FIRSTHDR(&m); c; c = next_control(&m, c)) {
        if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
            struct ucred cred;
            CHECK(c->cmsg_len == CMSG_LEN(sizeof(cred)));
            memcpy(&cred, CMSG_DATA(c), sizeof(cred));
            unsigned id = observer ? 0 : 65534;
            CHECK(cred.pid == 0 && cred.uid == id && cred.gid == id);
            seen |= 1;
        }
        if (c->cmsg_level == SOL_NETLINK && c->cmsg_type == NETLINK_PKTINFO) {
            uint32_t group;
            CHECK(c->cmsg_len == CMSG_LEN(sizeof(group)));
            memcpy(&group, CMSG_DATA(c), sizeof(group));
            CHECK(group == 0);
            seen |= 2;
        }
    }
    CHECK(seen == 3);
    if (!observer) _exit(0);
    int status;
    CHECK(waitpid(observer, &status, 0) == observer && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    for (int i = 0; i < 2; ++i) {
        if (i) request_error(fd, 71);
        m.msg_control = boundary - i * sizeof(struct cmsghdr);
        m.msg_controllen = sizeof(control);
        CHECK(syscall(SYS_recvmsg, fd, &m, MSG_DONTWAIT) == n);
        CHECK(!m.msg_controllen && !(m.msg_flags & MSG_CTRUNC));
        validate(&r, n, 70 + i);
        CHECK(recv(fd, &r, sizeof(r), MSG_DONTWAIT) == -1 && errno == EAGAIN);
    }
}

// netlink_rcv_skb walks all messages, skips non-requests, and acknowledges
// control messages without dispatching their payload to rtnetlink.
static void acknowledgements(int fd)
{
    struct {
        struct nlmsghdr h;
        uint8_t family;
    } batch[3] = {0};
    for (unsigned i = 0; i < 3; ++i) {
        batch[i].h.nlmsg_len = NLMSG_LENGTH(1);
        batch[i].h.nlmsg_type = RTM_GETROUTE;
        batch[i].h.nlmsg_seq = 90 + i;
    }
    batch[1].h.nlmsg_flags = NLM_F_ACK | NLM_F_REQUEST;
    batch[1].h.nlmsg_type = NLMSG_NOOP;
    batch[2].h.nlmsg_flags = NLM_F_REQUEST;
    CHECK(write(fd, batch, sizeof(batch)) == sizeof(batch));
    struct response reply;
    readable(fd);
    CHECK(read(fd, &reply, sizeof(reply)) == NLMSG_LENGTH(sizeof(struct nlmsgerr)));
    CHECK(reply.h.nlmsg_type == NLMSG_ERROR && reply.h.nlmsg_flags == NLM_F_CAPPED);
    CHECK(reply.h.nlmsg_seq == 91 && reply.error.error == 0);
    CHECK(!memcmp(&reply.error.msg, &batch[1].h, sizeof(reply.error.msg)));
    readable(fd);
    ssize_t n = read(fd, &reply, sizeof(reply));
    CHECK(n > 0 && !(reply.h.nlmsg_flags & NLM_F_CAPPED));
    validate(&reply, n, 92);
    int cap = 1;
    CHECK(setsockopt(fd, SOL_NETLINK, NETLINK_CAP_ACK, &cap, sizeof(cap)) == 0);
    socklen_t length = sizeof(cap);
    cap = 0;
    CHECK(getsockopt(fd, SOL_NETLINK, NETLINK_CAP_ACK, &cap, &length) == 0);
    CHECK(cap == 1 && length == sizeof(cap));
    request_error(fd, 93);
    readable(fd);
    CHECK(read(fd, &reply, sizeof(reply)) == NLMSG_LENGTH(sizeof(struct nlmsgerr)));
    CHECK(reply.h.nlmsg_type == NLMSG_ERROR && reply.h.nlmsg_flags == NLM_F_CAPPED);
    CHECK(reply.h.nlmsg_seq == 93 && reply.error.error < 0);
    CHECK(reply.error.msg.nlmsg_seq == 93 && reply.error.msg.nlmsg_len == NLMSG_LENGTH(1));
    cap = 0;
    CHECK(setsockopt(fd, SOL_NETLINK, NETLINK_CAP_ACK, &cap, sizeof(cap)) == 0);
    CHECK(recv(fd, &reply, sizeof(reply), MSG_DONTWAIT) == -1 && errno == EAGAIN);
}

void check_message_faults(int fd, int packet)
{
    acknowledgements(fd);
    long page = sysconf(_SC_PAGESIZE);
    CHECK(page > 0);
    char *mem = mmap(NULL, page * 2, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(mem != MAP_FAILED && mprotect(mem + page, page, PROT_NONE) == 0);
    int pipefd[2];
    CHECK(pipe(pipefd) == 0);
    int fds[] = {-1, pipefd[0], fd, packet};
    int errors[] = {EBADF, ENOTSOCK, EFAULT, EFAULT};
    struct mmsghdr bad = {.msg_hdr = {.msg_iov = (void *)(mem + page), .msg_iovlen = 1}};
    for (int i = 0; i < 4; ++i) {
        CHECK(syscall(SYS_recvmmsg, fds[i], &bad, 1, MSG_DONTWAIT, NULL) == -1 && errno == errors[i]);
        if (i < 2) continue;
        struct sockaddr_storage a, before;
        memset(&a, 0x5a, sizeof(a));
        before = a;
        socklen_t n = (socklen_t)-1;
        CHECK(syscall(SYS_getsockname, fds[i], &a, &n) == -1 && errno == EINVAL);
        CHECK(n == (socklen_t)-1 && !memcmp(&before, &a, sizeof(a)));
    }
    CHECK(close(pipefd[0]) == 0 && close(pipefd[1]) == 0);
    struct response reply[2];
    struct iovec v[] = {{&reply[0], sizeof(reply[0])}, {&reply[1], sizeof(reply[1])}};
    struct mmsghdr batch[2] = {0};
    for (int i = 0; i < 2; ++i) {
        batch[i].msg_hdr.msg_iov = v + i;
        batch[i].msg_hdr.msg_iovlen = 1;
    }
    CHECK(recvmmsg(packet, batch, 1, MSG_DONTWAIT, NULL) == -1 && errno == EAGAIN);
    int flags = fcntl(packet, F_GETFL);
    CHECK(flags >= 0 && fcntl(packet, F_SETFL, flags | O_NONBLOCK) == 0);
    CHECK(recvmmsg(packet, batch, 1, 0, NULL) == -1 && errno == EAGAIN);
    CHECK(fcntl(packet, F_SETFL, flags) == 0);
    request_error(fd, 60);
    request_error(fd, 61);
    request_error(fd, 62);
    struct iovec torn = {mem + page - 8, sizeof(struct response)};
    bad.msg_hdr.msg_iov = &torn;
    CHECK(recvmmsg(fd, &bad, 1, MSG_DONTWAIT, NULL) == -1 && errno == EFAULT);
    CHECK(recvmmsg(fd, batch, 2, MSG_DONTWAIT, NULL) == 2);
    validate(reply, batch[0].msg_len, 61);
    validate(reply + 1, batch[1].msg_len, 62);
    metadata(fd, mem + page);
    CHECK(munmap(mem, page * 2) == 0);
}

static void route_change(int fd, int index, const uint8_t *gateway, int type)
{
    struct {
        struct nlmsghdr h;
        struct rtmsg route;
        struct rtattr via;
        uint8_t gw[4];
        struct rtattr output;
        int dev;
    } r = {.h = {.nlmsg_len = sizeof(r), .nlmsg_type = type, .nlmsg_seq = 80,
                 .nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK},
           .route = {.rtm_family = AF_INET, .rtm_table = RT_TABLE_MAIN,
                     .rtm_protocol = RTPROT_BOOT, .rtm_type = RTN_UNICAST},
           .via = {.rta_type = RTA_GATEWAY, .rta_len = RTA_LENGTH(4)},
           .output = {.rta_type = RTA_OIF, .rta_len = RTA_LENGTH(4)}, .dev = index};
    if (type == RTM_NEWROUTE) r.h.nlmsg_flags |= NLM_F_CREATE | NLM_F_EXCL;
    memcpy(r.gw, gateway, 4);
    CHECK(write(fd, &r, sizeof(r)) == sizeof(r));
    struct response ack;
    readable(fd);
    CHECK(read(fd, &ack, sizeof(ack)) >= (ssize_t)NLMSG_LENGTH(sizeof(ack.error)));
    CHECK(ack.h.nlmsg_type == NLMSG_ERROR && ack.h.nlmsg_seq == 80 && ack.error.error == 0);
}

static void routes(int fd, int index, const uint8_t *gateway, unsigned size, int flags, int expected)
{
    struct { struct nlmsghdr h; struct rtmsg body; } q = {
        .h = {.nlmsg_len = NLMSG_LENGTH(size), .nlmsg_type = RTM_GETROUTE, .nlmsg_seq = 81,
              .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP},
        .body = {.rtm_family = AF_INET, .rtm_table = RT_TABLE_LOCAL, .rtm_flags = flags}
    };
    size_t bytes = size == 5 ? sizeof(q) : q.h.nlmsg_len;
    CHECK(write(fd, &q, bytes) == (ssize_t)bytes);
    int matches = 0;
    for (;;) {
        _Alignas(struct nlmsghdr) char data[16384];
        readable(fd);
        ssize_t n = recv(fd, data, sizeof(data), MSG_TRUNC);
        CHECK(n > 0 && (size_t)n <= sizeof(data));
        unsigned left = n;
        for (struct nlmsghdr *h = (void *)data; NLMSG_OK(h, left); h = NLMSG_NEXT(h, left)) {
            CHECK(h->nlmsg_seq == 81 && NLMSG_ALIGN(h->nlmsg_len) <= left);
            if (h->nlmsg_type == NLMSG_DONE) {
                CHECK(matches == expected && NLMSG_ALIGN(h->nlmsg_len) == left);
                return;
            }
            CHECK(h->nlmsg_type == RTM_NEWROUTE && h->nlmsg_len >= NLMSG_LENGTH(sizeof(struct rtmsg)));
            struct rtmsg *r = NLMSG_DATA(h);
            CHECK(r->rtm_family == AF_INET);
            if (r->rtm_dst_len || r->rtm_table != RT_TABLE_MAIN) continue;
            int attrs = RTM_PAYLOAD(h), seen = 0;
            for (struct rtattr *a = RTM_RTA(r); RTA_OK(a, attrs); a = RTA_NEXT(a, attrs)) {
                if (a->rta_type == RTA_OIF || a->rta_type == RTA_GATEWAY) {
                    CHECK(RTA_PAYLOAD(a) == 4);
                    if (a->rta_type == RTA_OIF) {
                        CHECK(!memcmp(&index, RTA_DATA(a), 4));
                        seen |= 1;
                    } else {
                        CHECK(!memcmp(gateway, RTA_DATA(a), 4));
                        seen |= 2;
                    }
                }
                if (a->rta_type == RTA_PRIORITY) CHECK(RTA_PAYLOAD(a) == 4);
            }
            CHECK(!attrs && seen == 3);
            ++matches;
        }
        CHECK(!left);
    }
}

static void route_get(int fd, int index, int family, const char *destination,
                      const char *source, const uint8_t *gateway)
{
    struct {
        struct nlmsghdr h;
        struct rtmsg msg;
        struct rtattr dst;
        uint8_t data[16];
        struct rtattr output;
        int dev;
    } q = {.h = {.nlmsg_type = RTM_GETROUTE, .nlmsg_seq = 84, .nlmsg_flags = NLM_F_REQUEST},
           .msg = {.rtm_family = family}, .dst = {.rta_type = RTA_DST}};
    unsigned size = family == AF_INET ? 4 : 16;
    uint8_t src[16];
    CHECK(inet_pton(family, destination, q.data) == 1 && inet_pton(family, source, src) == 1);
    q.msg.rtm_dst_len = size * 8;
    q.dst.rta_len = RTA_LENGTH(size);
    q.h.nlmsg_len = NLMSG_LENGTH(sizeof(q.msg) + RTA_SPACE(size));
    if (family == AF_INET) {
        q.msg.rtm_flags = RTM_F_LOOKUP_TABLE;
    } else {
        q.output = (struct rtattr){.rta_type = RTA_OIF, .rta_len = RTA_LENGTH(4)};
        q.dev = index;
        q.h.nlmsg_len = sizeof(q);
    }
    CHECK(write(fd, &q, q.h.nlmsg_len) == q.h.nlmsg_len);
    _Alignas(struct nlmsghdr) char buf[4096];
    readable(fd);
    ssize_t n = recv(fd, buf, sizeof(buf), MSG_TRUNC);
    CHECK(n > 0 && (size_t)n <= sizeof(buf));
    struct nlmsghdr *h = (void *)buf;
    CHECK(NLMSG_OK(h, (unsigned)n) && NLMSG_ALIGN(h->nlmsg_len) == (unsigned)n);
    CHECK(h->nlmsg_seq == 84 && h->nlmsg_type == RTM_NEWROUTE && !(h->nlmsg_flags & NLM_F_MULTI));
    CHECK(h->nlmsg_len >= NLMSG_LENGTH(sizeof(struct rtmsg)));
    struct rtmsg *r = NLMSG_DATA(h);
    CHECK(r->rtm_family == family && r->rtm_dst_len == size * 8 && r->rtm_type == RTN_UNICAST);
    int len = RTM_PAYLOAD(h), seen = 0;
    for (struct rtattr *p = RTM_RTA(r); RTA_OK(p, len); p = RTA_NEXT(p, len)) {
        switch (p->rta_type) {
        case RTA_DST:
            CHECK(RTA_PAYLOAD(p) == size && !memcmp(q.data, RTA_DATA(p), size));
            seen |= 1;
            break;
        case RTA_PREFSRC:
            CHECK(RTA_PAYLOAD(p) == size && !memcmp(src, RTA_DATA(p), size));
            seen |= 2;
            break;
        case RTA_OIF:
            CHECK(RTA_PAYLOAD(p) == 4 && !memcmp(&index, RTA_DATA(p), 4));
            seen |= 4;
            break;
        case RTA_GATEWAY:
            CHECK(gateway && RTA_PAYLOAD(p) == size && !memcmp(gateway, RTA_DATA(p), size));
            seen |= 8;
            break;
        }
    }
    CHECK(!len && seen == (gateway ? 15 : 7));
}

static void ipv6_request(int fd, int index, int type, const struct in6_addr *ip,
                         int error, int probe)
{
    struct {
        struct nlmsghdr h;
        union {
            struct {
                struct ifaddrmsg msg;
                struct rtattr attr;
                struct in6_addr ip;
                struct rtattr extended;
                uint32_t flags;
            } addr;
            struct {
                struct rtmsg msg;
                struct rtattr attr;
                struct in6_addr ip;
                struct rtattr output;
                int dev;
            } route;
        } u;
    } q = {.h = {.nlmsg_type = type, .nlmsg_seq = 82, .nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK}};
    if (type == RTM_NEWADDR || type == RTM_NEWROUTE)
        q.h.nlmsg_flags |= NLM_F_CREATE | NLM_F_EXCL;
    if (type == RTM_NEWADDR || type == RTM_DELADDR) {
        q.h.nlmsg_len = NLMSG_LENGTH(sizeof(q.u.addr));
        q.u.addr.msg = (struct ifaddrmsg){.ifa_family = AF_INET6, .ifa_prefixlen = 64,
                                         .ifa_flags = type == RTM_NEWADDR ? IFA_F_NODAD : 0,
                                         .ifa_index = index};
        q.u.addr.attr = (struct rtattr){.rta_type = IFA_ADDRESS, .rta_len = RTA_LENGTH(16)};
        q.u.addr.ip = *ip;
        if (probe)
            q.u.addr.extended = (struct rtattr){.rta_type = IFA_FLAGS, .rta_len = RTA_LENGTH(4)};
        else
            q.h.nlmsg_len -= RTA_SPACE(4);
    } else {
        q.h.nlmsg_len = NLMSG_LENGTH(sizeof(q.u.route));
        q.u.route.msg = (struct rtmsg){.rtm_family = AF_INET6, .rtm_dst_len = 64,
                                      .rtm_table = RT_TABLE_MAIN, .rtm_protocol = RTPROT_BOOT,
                                      .rtm_type = RTN_UNICAST};
        q.u.route.attr = (struct rtattr){.rta_type = RTA_DST, .rta_len = RTA_LENGTH(16)};
        q.u.route.ip = *ip;
        q.u.route.output = (struct rtattr){.rta_type = RTA_OIF, .rta_len = RTA_LENGTH(4)};
        q.u.route.dev = index;
    }
    CHECK(write(fd, &q, q.h.nlmsg_len) == q.h.nlmsg_len);
    struct response ack;
    readable(fd);
    CHECK(read(fd, &ack, sizeof(ack)) >= (ssize_t)NLMSG_LENGTH(sizeof(ack.error)));
    CHECK(ack.h.nlmsg_type == NLMSG_ERROR && ack.h.nlmsg_seq == 82 && ack.error.error == -error);
}

static void ipv6_change(int fd, int index, int type, const struct in6_addr *ip, int error)
{
    ipv6_request(fd, index, type, ip, error, 0);
}

static unsigned ipv6_dump(int fd, int index, int type, const struct in6_addr *ip,
                          int expected, int priority)
{
    struct { struct nlmsghdr h; uint8_t family; } q = {
        .h = {.nlmsg_len = NLMSG_LENGTH(1), .nlmsg_type = type, .nlmsg_seq = 83,
              .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP}, .family = AF_INET6
    };
    CHECK(write(fd, &q, q.h.nlmsg_len) == q.h.nlmsg_len);
    int matches = 0;
    unsigned flags = 0;
    for (;;) {
        _Alignas(struct nlmsghdr) char data[16384];
        readable(fd);
        ssize_t n = recv(fd, data, sizeof(data), MSG_TRUNC);
        CHECK(n > 0 && (size_t)n <= sizeof(data));
        unsigned left = n;
        for (struct nlmsghdr *h = (void *)data; NLMSG_OK(h, left); h = NLMSG_NEXT(h, left)) {
            CHECK(h->nlmsg_seq == 83 && NLMSG_ALIGN(h->nlmsg_len) <= left);
            if (h->nlmsg_type == NLMSG_DONE) {
                CHECK(matches == expected && NLMSG_ALIGN(h->nlmsg_len) == left);
                return flags;
            }
            if (type == RTM_GETADDR) {
                CHECK(h->nlmsg_type == RTM_NEWADDR && h->nlmsg_len >= NLMSG_LENGTH(sizeof(struct ifaddrmsg)));
                struct ifaddrmsg *a = NLMSG_DATA(h);
                CHECK(a->ifa_family == AF_INET6);
                int len = IFA_PAYLOAD(h), matched = 0;
                uint32_t extended = UINT32_MAX;
                for (struct rtattr *p = IFA_RTA(a); RTA_OK(p, len); p = RTA_NEXT(p, len)) {
                    if (p->rta_type == IFA_FLAGS) {
                        CHECK(RTA_PAYLOAD(p) == sizeof(extended));
                        memcpy(&extended, RTA_DATA(p), sizeof(extended));
                    }
                    if (p->rta_type != IFA_ADDRESS) continue;
                    CHECK(RTA_PAYLOAD(p) == 16);
                    if (memcmp(ip, RTA_DATA(p), 16)) continue;
                    CHECK(a->ifa_index == (unsigned)index && a->ifa_prefixlen == 64);
                    matched = 1;
                    ++matches;
                }
                CHECK(!len);
                if (matched) {
                    CHECK(extended != UINT32_MAX && a->ifa_flags == (extended & 255));
                    flags = extended;
                }
            } else {
                CHECK(h->nlmsg_type == RTM_NEWROUTE && h->nlmsg_len >= NLMSG_LENGTH(sizeof(struct rtmsg)));
                struct rtmsg *r = NLMSG_DATA(h);
                CHECK(r->rtm_family == AF_INET6);
                int len = RTM_PAYLOAD(h), found = 0, dev = 0, metric = 0;
                for (struct rtattr *p = RTM_RTA(r); RTA_OK(p, len); p = RTA_NEXT(p, len)) {
                    if (p->rta_type == RTA_DST) {
                        CHECK(RTA_PAYLOAD(p) == 16);
                        found = !memcmp(ip, RTA_DATA(p), 16);
                    } else if (p->rta_type == RTA_OIF || p->rta_type == RTA_PRIORITY) {
                        CHECK(RTA_PAYLOAD(p) == 4);
                        memcpy(p->rta_type == RTA_OIF ? &dev : &metric, RTA_DATA(p), 4);
                    }
                }
                CHECK(!len);
                if (!found) continue;
                CHECK(r->rtm_dst_len == 64 && r->rtm_table == RT_TABLE_MAIN);
                CHECK(dev == index && (!priority || metric == priority));
                ++matches;
            }
        }
        CHECK(!left);
    }
}

static long long now_ms(void)
{
    struct timespec ts;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &ts) == 0);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

/* A second node probing the same address uses its own MAC and no nonce. */
static void observe_solicitation(int tap, const struct in6_addr *ip, int conflict)
{
    long long deadline = now_ms() + 5000;
    struct pollfd p = {.fd = tap, .events = POLLIN};
    for (;;) {
        uint8_t packet[2048];
        int left = deadline - now_ms();
        CHECK(left > 0 && poll(&p, 1, left) == 1 && (p.revents & POLLIN));
        ssize_t count = read(tap, packet, sizeof(packet));
        CHECK(count > 0);
        if (count < 78 || packet[12] != 0x86 || packet[13] != 0xdd || packet[20] != IPPROTO_ICMPV6 ||
            packet[54] != 135 || memcmp(packet + 62, ip, 16))
            continue;
        CHECK(packet[21] == 255 && !memcmp(packet + 22, &in6addr_any, 16));
        struct in6_addr solicited;
        CHECK(inet_pton(AF_INET6, "ff02::1:ff00:0", &solicited) == 1);
        memcpy(solicited.s6_addr + 13, ip->s6_addr + 13, 3);
        CHECK(!memcmp(packet + 38, &solicited, 16));
        if (conflict) {
            const uint8_t other[6] = {2, 0x73, 0x67, 0x73, 0x44, 0x77};
            memcpy(packet + 6, other, sizeof(other));
            packet[18] = 0;
            packet[19] = 24;
            packet[56] = packet[57] = 0;
            uint32_t sum = 24 + IPPROTO_ICMPV6;
            for (int i = 22; i < 78; i += 2)
                sum += (packet[i] << 8) | packet[i + 1];
            while (sum >> 16)
                sum = (sum & 0xffff) + (sum >> 16);
            packet[56] = (~sum >> 8) & 0xff;
            packet[57] = ~sum & 0xff;
            CHECK(write(tap, packet, 78) == 78);
        }
        return;
    }
}

static void check_dad(int fd, int tap, int index, int conflict)
{
    struct sockaddr_in6 addr = {.sin6_family = AF_INET6};
    struct in6_addr *ip = &addr.sin6_addr;
    CHECK(inet_pton(AF_INET6, conflict ? "fd73:6773:2::16" : "fd73:6773:2::15", ip) == 1);
    /* IFA_FLAGS overrides the legacy NODAD bit in ifaddrmsg. */
    ipv6_request(fd, index, RTM_NEWADDR, ip, 0, 1);
    unsigned pending = IFA_F_PERMANENT | IFA_F_TENTATIVE;
    CHECK(ipv6_dump(fd, index, RTM_GETADDR, ip, 1, 0) == pending);
    int sock = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK(sock >= 0 && bind(sock, (void *)&addr, sizeof(addr)) == -1 && errno == EADDRNOTAVAIL);
    observe_solicitation(tap, ip, conflict);
    unsigned expected = conflict ? pending | IFA_F_DADFAILED : IFA_F_PERMANENT;
    long long deadline = now_ms() + 5000;
    for (;;) {
        unsigned flags = ipv6_dump(fd, index, RTM_GETADDR, ip, 1, 0);
        if (flags == expected) break;
        CHECK(flags == pending && now_ms() < deadline);
        CHECK(poll(NULL, 0, 20) == 0);
    }
    int result = bind(sock, (void *)&addr, sizeof(addr));
    CHECK(conflict ? (result == -1 && errno == EADDRNOTAVAIL) : result == 0);
    CHECK(close(sock) == 0);
    ipv6_change(fd, index, RTM_DELADDR, ip, 0);
    ipv6_dump(fd, index, RTM_GETADDR, ip, 0, 0);
    printf("link-control IPv6 DAD %s PASS\n", conflict ? "duplicate" : "ready");
}

static void check_ipv6(int fd, int index)
{
    struct in6_addr local, dst, connected;
    CHECK(inet_pton(AF_INET6, "fd73:6773::", &connected) == 1);
    CHECK(inet_pton(AF_INET6, "fd73:6773::15", &local) == 1);
    CHECK(inet_pton(AF_INET6, "fd73:6773:1::", &dst) == 1);
    ipv6_change(fd, index, RTM_NEWADDR, &local, 0);
    CHECK(ipv6_dump(fd, index, RTM_GETADDR, &local, 1, 0) == (IFA_F_PERMANENT | IFA_F_NODAD));
    ipv6_dump(fd, index, RTM_GETROUTE, &connected, 1, 0);
    route_get(fd, index, AF_INET6, "fd73:6773::16", "fd73:6773::15", NULL);
    ipv6_change(fd, index, RTM_NEWROUTE, &dst, 0);
    ipv6_dump(fd, index, RTM_GETROUTE, &dst, 1, 1024);
    ipv6_change(fd, index, RTM_DELROUTE, &dst, 0);
    ipv6_dump(fd, index, RTM_GETROUTE, &dst, 0, 1024);
    ipv6_change(fd, index, RTM_DELROUTE, &dst, ESRCH);
    ipv6_change(fd, index, RTM_DELADDR, &local, 0);
    ipv6_dump(fd, index, RTM_GETADDR, &local, 0, 0);
    ipv6_dump(fd, index, RTM_GETROUTE, &connected, 0, 0);
    ipv6_change(fd, index, RTM_DELADDR, &local, EADDRNOTAVAIL);
}

enum receive_action { DEQUEUE, GROW_AND_PEEK, CLOSE_RECEIVER };

// The first datagram already exceeds the receive budget. A blocked sender
// must recheck both capacity and destination after a receive or close.
static void blocked_unicast(int tx, int rx, struct sockaddr_nl *dest, enum receive_action action)
{
    int ready[2];
    CHECK(pipe(ready) == 0);
    pid_t sender = fork();
    CHECK(sender >= 0);
    char byte = 0;
    if (!sender) {
        CHECK(close(rx) == 0 && close(ready[0]) == 0);
        CHECK(write(ready[1], "r", 1) == 1);
        ssize_t n = sendto(tx, "y", 1, 0, (void *)dest, sizeof(*dest));
        if (action == CLOSE_RECEIVER)
            CHECK(n == -1 && errno == ECONNREFUSED);
        else
            CHECK(n == 1);
        _exit(0);
    }
    CHECK(close(ready[1]) == 0 && read(ready[0], &byte, 1) == 1);
    CHECK(close(ready[0]) == 0);
    wait_until_sleeping(sender);
    if (action == CLOSE_RECEIVER) {
        CHECK(close(rx) == 0);
    } else if (action == GROW_AND_PEEK) {
        int capacity = 65536;
        CHECK(setsockopt(rx, SOL_SOCKET, SO_RCVBUF, &capacity, sizeof(capacity)) == 0);
        CHECK(recv(rx, &byte, 1, MSG_DONTWAIT | MSG_PEEK) == 1 && byte == 0);
    } else {
        CHECK(recv(rx, &byte, 1, MSG_DONTWAIT) == 1 && byte == 0);
    }
    int status;
    CHECK(waitpid(sender, &status, 0) == sender && WIFEXITED(status) && !WEXITSTATUS(status));
}

static void netlink_buffers(void)
{
    int tx = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    int rx = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    struct sockaddr_nl dest = {.nl_family = AF_NETLINK};
    socklen_t len = sizeof(dest);
    CHECK(tx >= 0 && rx >= 0 && bind(rx, (void *)&dest, len) == 0);
    CHECK(getsockname(rx, (void *)&dest, &len) == 0 && dest.nl_pid != 0);

    int send_size = 8192, recv_size = 4096, value;
    socklen_t size = sizeof(value);
    CHECK(setsockopt(tx, SOL_SOCKET, SO_SNDBUF, &send_size, size) == 0);
    CHECK(setsockopt(rx, SOL_SOCKET, SO_RCVBUF, &recv_size, size) == 0);
    CHECK(getsockopt(tx, SOL_SOCKET, SO_SNDBUF, &value, &size) == 0);
    CHECK(size == sizeof(value) && value == 2 * send_size);
    size_t limit = value - 32;
    CHECK(getsockopt(rx, SOL_SOCKET, SO_RCVBUF, &value, &size) == 0);
    CHECK(size == sizeof(value) && value == 2 * recv_size);

    // An empty queue admits one oversized packet. Peeking holds its full
    // charge, while a short consuming read releases the entire datagram.
    char *data = calloc(limit + 1, 1), byte;
    CHECK(data);
    CHECK(sendto(tx, data, limit + 1, MSG_DONTWAIT, (void *)&dest, len) == -1 && errno == EMSGSIZE);
    CHECK(sendto(tx, data, limit, MSG_DONTWAIT, (void *)&dest, len) == (ssize_t)limit);
    CHECK(recv(rx, &byte, 1, MSG_DONTWAIT | MSG_PEEK | MSG_TRUNC) == (ssize_t)limit);
    CHECK(sendto(tx, "x", 1, MSG_DONTWAIT, (void *)&dest, len) == -1 && errno == EAGAIN);
    blocked_unicast(tx, rx, &dest, DEQUEUE);
    CHECK(recv(rx, &byte, 1, MSG_DONTWAIT) == 1 && byte == 'y');

    // PEEK lets a sender observe a larger budget without consuming the
    // original datagram. Wait for that send before draining either record.
    CHECK(sendto(tx, data, limit, MSG_DONTWAIT, (void *)&dest, len) == (ssize_t)limit);
    blocked_unicast(tx, rx, &dest, GROW_AND_PEEK);
    CHECK(recv(rx, &byte, 1, MSG_DONTWAIT | MSG_TRUNC) == (ssize_t)limit && byte == 0);
    CHECK(recv(rx, &byte, 1, MSG_DONTWAIT) == 1 && byte == 'y');
    CHECK(recv(rx, &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);

    CHECK(setsockopt(rx, SOL_SOCKET, SO_RCVBUF, &recv_size, sizeof(recv_size)) == 0);
    CHECK(sendto(tx, data, limit, MSG_DONTWAIT, (void *)&dest, len) == (ssize_t)limit);
    blocked_unicast(tx, rx, &dest, CLOSE_RECEIVER);
    free(data);
    CHECK(close(tx) == 0);
}

void check_routes(int fd, int tap, int index, const uint8_t *gateway)
{
    netlink_buffers();
    struct nlmsghdr short_frame = {.nlmsg_type = RTM_GETROUTE, .nlmsg_len = NLMSG_LENGTH(1),
                                    .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP};
    CHECK(write(fd, &short_frame, sizeof(short_frame)) == sizeof(short_frame));
    char byte;
    CHECK(recv(fd, &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    route_change(fd, index, gateway, RTM_NEWROUTE);
    route_get(fd, index, AF_INET, "203.0.113.17", "192.0.2.1", gateway);
    routes(fd, index, gateway, 1, 0, 1);
    routes(fd, index, gateway, 4, 0, 1);
    routes(fd, index, gateway, 5, RTM_F_PREFIX, 1);
    routes(fd, index, gateway, sizeof(struct rtmsg), RTM_F_CLONED, 1);
    routes(fd, index, gateway, sizeof(struct rtmsg), RTM_F_PREFIX, 0);
    route_change(fd, index, gateway, RTM_DELROUTE);
    routes(fd, index, gateway, sizeof(struct rtmsg), 0, 0);
    check_ipv6(fd, index);
    check_dad(fd, tap, index, 0);
    check_dad(fd, tap, index, 1);
}
