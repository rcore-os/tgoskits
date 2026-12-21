// SPDX-License-Identifier: GPL-2.0
//
// AF_NETLINK / NETLINK_ROUTE smoke test.  Verifies the basic socket
// shape and that RTM_GETLINK / RTM_GETROUTE return multipart dump responses
// instead of silently accepting requests without reporting kernel state.
//
// We inline the netlink uapi structs because musl does not ship
// <linux/netlink.h> / <linux/rtnetlink.h>.

#include "test_framework.h"

#include <fcntl.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

#ifndef AF_NETLINK
#define AF_NETLINK 16
#endif
#ifndef NETLINK_ROUTE
#define NETLINK_ROUTE 0
#endif

struct sockaddr_nl_inl {
    unsigned short nl_family;
    unsigned short nl_pad;
    unsigned int   nl_pid;
    unsigned int   nl_groups;
};

struct nlmsghdr_inl {
    unsigned int nlmsg_len;
    unsigned short nlmsg_type;
    unsigned short nlmsg_flags;
    unsigned int nlmsg_seq;
    unsigned int nlmsg_pid;
};

struct ifinfomsg_inl {
    unsigned char ifi_family;
    unsigned char __ifi_pad;
    unsigned short ifi_type;
    int ifi_index;
    unsigned int ifi_flags;
    unsigned int ifi_change;
};

struct rtmsg_inl {
    unsigned char rtm_family;
    unsigned char rtm_dst_len;
    unsigned char rtm_src_len;
    unsigned char rtm_tos;
    unsigned char rtm_table;
    unsigned char rtm_protocol;
    unsigned char rtm_scope;
    unsigned char rtm_type;
    unsigned int rtm_flags;
};

struct rtattr_inl {
    unsigned short rta_len;
    unsigned short rta_type;
};

#define NLMSG_REQUEST 0x01
#define NLMSG_DUMP    0x300
#define NLMSG_ERROR   2
#define NLMSG_DONE    3
#define RTM_GETLINK   18
#define RTM_NEWLINK   16
#define RTM_NEWROUTE  24
#define RTM_GETROUTE  26
#define IFLA_IFNAME   3

#define AF_INET_INL   2
#define RT_TABLE_MAIN 254
#define RTN_UNICAST   1

#define RTA_GATEWAY   5
#define RTA_OIF       4
#define RTA_PRIORITY  6

#define NLMSG_ALIGNTO 4U
#define NLMSG_ALIGN(len) (((len) + NLMSG_ALIGNTO - 1) & ~(NLMSG_ALIGNTO - 1))
#define NLMSG_HDRLEN ((int)NLMSG_ALIGN(sizeof(struct nlmsghdr_inl)))
#define NLMSG_LENGTH(len) ((len) + NLMSG_HDRLEN)
#define NLMSG_DATA(nlh) ((void *)((char *)(nlh) + NLMSG_LENGTH(0)))
#define NLMSG_NEXT(nlh, len)                                                                    \
    ((len) -= NLMSG_ALIGN((nlh)->nlmsg_len),                                                    \
     (struct nlmsghdr_inl *)((char *)(nlh) + NLMSG_ALIGN((nlh)->nlmsg_len)))
#define NLMSG_OK(nlh, len)                                                                       \
    ((len) >= (int)sizeof(struct nlmsghdr_inl) &&                                                \
     (nlh)->nlmsg_len >= sizeof(struct nlmsghdr_inl) &&                                          \
     (nlh)->nlmsg_len <= (unsigned int)(len))

#define RTA_ALIGNTO 4U
#define RTA_ALIGN(len) (((len) + RTA_ALIGNTO - 1) & ~(RTA_ALIGNTO - 1))
#define RTA_LENGTH(len) (RTA_ALIGN(sizeof(struct rtattr_inl)) + (len))
#define RTA_DATA(rta) ((void *)((char *)(rta) + RTA_LENGTH(0)))
#define RTA_NEXT(rta, attrlen)                                                                   \
    ((attrlen) -= RTA_ALIGN((rta)->rta_len),                                                     \
     (struct rtattr_inl *)((char *)(rta) + RTA_ALIGN((rta)->rta_len)))
#define RTA_OK(rta, len)                                                                         \
    ((len) >= (int)sizeof(struct rtattr_inl) && (rta)->rta_len >= sizeof(struct rtattr_inl) &&    \
     (rta)->rta_len <= (unsigned int)(len))
#define IFLA_RTA(r) ((struct rtattr_inl *)(((char *)(r)) + NLMSG_ALIGN(sizeof(struct ifinfomsg_inl))))
#define RTM_RTA(r) ((struct rtattr_inl *)(((char *)(r)) + NLMSG_ALIGN(sizeof(struct rtmsg_inl))))

static void check_getroute_dump(int fd, unsigned char family, size_t payload_len) {
    struct {
        struct nlmsghdr_inl nh;
        struct rtmsg_inl rtm;
    } req = {0};
    req.nh.nlmsg_len = NLMSG_LENGTH(payload_len);
    req.nh.nlmsg_type = RTM_GETROUTE;
    req.nh.nlmsg_flags = NLMSG_REQUEST | NLMSG_DUMP;
    req.nh.nlmsg_seq = 2;
    req.rtm.rtm_family = family;
    if (payload_len < sizeof(req.rtm)) {
        // An incomplete rtmsg is a legacy family-only dump, even if bytes
        // at the table offset are present. Linux ignores those fields.
        req.rtm.rtm_table = 255;
    }
    printf("  route dump: family=%u payload=%zu\n", family, payload_len);

    // The partial-header case also carries trailing bytes outside nlmsg_len.
    // Those bytes must not turn it into a complete rtmsg.
    size_t send_len = payload_len == 5 ? sizeof(req) : req.nh.nlmsg_len;
    ssize_t sent = syscall(SYS_sendto, fd, &req, send_len, 0, NULL, 0);
    CHECK(sent == (ssize_t)send_len, "send(RTM_GETROUTE) drained by kernel");

    char buf[4096];
    int saw_default = 0;
    int saw_gateway = 0;
    int saw_oif = 0;
    int saw_priority = 0;
    int saw_done = 0;
    while (!saw_done) {
        struct pollfd ready = {.fd = fd, .events = POLLIN};
        int polled = poll(&ready, 1, 5000);
        CHECK(polled == 1 && (ready.revents & POLLIN), "route dump response is ready");
        if (polled != 1 || !(ready.revents & POLLIN)) {
            break;
        }
        errno = 0;
        ssize_t n = syscall(SYS_read, fd, buf, sizeof(buf));
        CHECK(n > 0, "read(RTM_GETROUTE response) returns data");
        if (n <= 0) {
            break;
        }
        int remaining = (int)n;
        for (struct nlmsghdr_inl *nh = (struct nlmsghdr_inl *)buf; NLMSG_OK(nh, remaining);
             nh = NLMSG_NEXT(nh, remaining)) {
            if (nh->nlmsg_type == NLMSG_DONE) {
                saw_done = 1;
                break;
            }
            CHECK(nh->nlmsg_seq == req.nh.nlmsg_seq, "route response preserves request sequence");
            if (nh->nlmsg_type == NLMSG_ERROR) {
                CHECK(0, "route dump must not return NLMSG_ERROR");
                return;
            }
            if (nh->nlmsg_type != RTM_NEWROUTE) {
                continue;
            }
            CHECK(nh->nlmsg_len >= NLMSG_LENGTH(sizeof(struct rtmsg_inl)),
                  "route response contains a complete rtmsg");
            if (nh->nlmsg_len < NLMSG_LENGTH(sizeof(struct rtmsg_inl))) {
                continue;
            }

            struct rtmsg_inl *rtm = NLMSG_DATA(nh);
            if (rtm->rtm_family != AF_INET_INL || rtm->rtm_dst_len != 0 ||
                rtm->rtm_table != RT_TABLE_MAIN || rtm->rtm_type != RTN_UNICAST) {
                continue;
            }
            saw_default = 1;
            int len = (int)nh->nlmsg_len - NLMSG_LENGTH(sizeof(*rtm));
            for (struct rtattr_inl *attr = RTM_RTA(rtm); RTA_OK(attr, len);
                 attr = RTA_NEXT(attr, len)) {
                unsigned int value = 0;
                if (attr->rta_len >= RTA_LENGTH(sizeof(value))) {
                    memcpy(&value, RTA_DATA(attr), sizeof(value));
                }
                if (attr->rta_type == RTA_GATEWAY && value != 0) {
                    saw_gateway = 1;
                } else if (attr->rta_type == RTA_OIF && value != 0) {
                    saw_oif = 1;
                } else if (attr->rta_type == RTA_PRIORITY) {
                    saw_priority = 1;
                }
            }
        }
    }
    CHECK(saw_default, "RTM_GETROUTE reports an IPv4 main-table default route");
    CHECK(saw_gateway, "default route includes RTA_GATEWAY");
    CHECK(saw_oif, "default route includes RTA_OIF");
    CHECK(saw_priority, "default route includes RTA_PRIORITY");
    CHECK(saw_done, "RTM_GETROUTE dump ends with NLMSG_DONE");
}


static void check_truncated_route_dump(void) {
    int fd = socket(AF_NETLINK, SOCK_RAW | SOCK_NONBLOCK, NETLINK_ROUTE);
    CHECK(fd >= 0, "create socket for truncated route request");
    if (fd < 0) {
        return;
    }
    struct {
        struct nlmsghdr_inl nh;
        struct rtmsg_inl rtm;
    } req = {0};
    req.nh.nlmsg_len = sizeof(req);
    req.nh.nlmsg_type = RTM_GETROUTE;
    req.nh.nlmsg_flags = NLMSG_REQUEST | NLMSG_DUMP;
    req.nh.nlmsg_seq = 0x700;
    req.rtm.rtm_family = AF_INET_INL;
    size_t send_len = NLMSG_LENGTH(1);
    CHECK(syscall(SYS_sendto, fd, &req, send_len, 0, NULL, 0) == (ssize_t)send_len,
          "send a datagram shorter than its declared netlink length");
    struct pollfd ready = {.fd = fd, .events = POLLIN};
    int polled = poll(&ready, 1, 5000);
    CHECK(polled >= 0, "wait for truncated route request result");
    if (polled > 0) {
        unsigned char buf[4096];
        ssize_t n = syscall(SYS_read, fd, buf, sizeof(buf));
        CHECK(n >= NLMSG_HDRLEN, "malformed request reply contains a header");
        if (n >= NLMSG_HDRLEN) {
            struct nlmsghdr_inl *nh = (struct nlmsghdr_inl *)buf;
            CHECK(nh->nlmsg_type == NLMSG_ERROR,
                  "truncated route request must not produce a successful dump");
        }
    }
    // Linux drops a truncated netlink frame before protocol dispatch; Starry
    // has historically queued NLMSG_ERROR. Neither may return a route dump.
    close(fd);
}

int main(void) {
    TEST_START("netlink rtnetlink");

    int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    CHECK(fd >= 0, "socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE)");
    if (fd < 0) {
        TEST_DONE();
    }

    struct sockaddr_nl_inl addr = {0};
    addr.nl_family = AF_NETLINK;
    addr.nl_pid = 0;     // let kernel pick (== getpid())
    addr.nl_groups = 0;  // unicast only
    CHECK_RET(bind(fd, (struct sockaddr *)&addr, sizeof(addr)), 0,
              "bind(sockaddr_nl)");

    struct sockaddr_nl_inl got = {0};
    socklen_t slen = sizeof(got);
    CHECK_RET(getsockname(fd, (struct sockaddr *)&got, &slen), 0,
              "getsockname round-trip");
    CHECK(got.nl_family == AF_NETLINK, "getsockname: nl_family == AF_NETLINK");

    unsigned char rejected_addr[sizeof(struct sockaddr_storage)];
    unsigned char untouched[sizeof(rejected_addr)];
    memset(rejected_addr, 0xA5, sizeof(rejected_addr));
    memcpy(untouched, rejected_addr, sizeof(untouched));
    socklen_t rejected_len = (socklen_t)-1;
    CHECK_ERR(syscall(SYS_getsockname, fd, rejected_addr, &rejected_len), EINVAL,
              "Netlink getsockname rejects a negative output length");
    CHECK(rejected_len == (socklen_t)-1 &&
              memcmp(rejected_addr, untouched, sizeof(rejected_addr)) == 0,
          "Netlink getsockname preserves both outputs on length rejection");

    // Send a well-formed RTM_GETLINK dump request. The kernel must return
    // at least one RTM_NEWLINK and terminate the multipart dump.
    struct {
        struct nlmsghdr_inl  nh;
        struct ifinfomsg_inl ifi;
    } req = {0};
    req.nh.nlmsg_len = sizeof(req);
    req.nh.nlmsg_type = RTM_GETLINK;
    req.nh.nlmsg_flags = NLMSG_REQUEST | NLMSG_DUMP;
    req.nh.nlmsg_seq = 1;
    req.nh.nlmsg_pid = 0;
    req.ifi.ifi_family = 0; // AF_UNSPEC

    ssize_t sent = send(fd, &req, sizeof(req), 0);
    CHECK(sent == (ssize_t)sizeof(req), "send(RTM_GETLINK) drained by kernel");

    char buf[4096];
    int saw_link = 0;
    int saw_lo = 0;
    int saw_done = 0;
    while (!saw_done) {
        errno = 0;
        ssize_t n = read(fd, buf, sizeof(buf));
        CHECK(n > 0, "read(RTM_GETLINK response) returns data");
        if (n <= 0) {
            break;
        }
        int remaining = (int)n;
        for (struct nlmsghdr_inl *nh = (struct nlmsghdr_inl *)buf; NLMSG_OK(nh, remaining);
             nh = NLMSG_NEXT(nh, remaining)) {
            if (nh->nlmsg_type == NLMSG_DONE) {
                saw_done = 1;
                break;
            }
            if (nh->nlmsg_type != RTM_NEWLINK) {
                continue;
            }

            saw_link = 1;
            struct ifinfomsg_inl *ifi = NLMSG_DATA(nh);
            int len = (int)nh->nlmsg_len - NLMSG_LENGTH(sizeof(*ifi));
            for (struct rtattr_inl *attr = IFLA_RTA(ifi); RTA_OK(attr, len);
                 attr = RTA_NEXT(attr, len)) {
                if (attr->rta_type == IFLA_IFNAME &&
                    strcmp((const char *)RTA_DATA(attr), "lo") == 0) {
                    saw_lo = 1;
                }
            }
        }
    }
    CHECK(saw_link, "RTM_GETLINK returns at least one RTM_NEWLINK");
    CHECK(saw_lo, "RTM_GETLINK includes loopback ifname");
    CHECK(saw_done, "RTM_GETLINK dump ends with NLMSG_DONE");

    check_getroute_dump(fd, AF_INET_INL, sizeof(struct rtmsg_inl));
    check_getroute_dump(fd, AF_INET_INL, 1);
    check_getroute_dump(fd, AF_UNSPEC, 1);
    check_getroute_dump(fd, AF_INET_INL, 5);
    check_truncated_route_dump();

    int fl = fcntl(fd, F_GETFL, 0);
    CHECK_RET(fcntl(fd, F_SETFL, fl | O_NONBLOCK), 0, "F_SETFL O_NONBLOCK");

    // Regression: sending another netlink request must not clear
    // responses still sitting in the receive queue. Earlier
    // revisions clear()ed the queue on every write, which would
    // drop async broadcasts (uevent, rtnetlink events) that arrived
    // before a `send(RTM_GETLINK)`. We can't deterministically
    // trigger a broadcast from user-space, but stacking two
    // RTM_GETLINK requests back-to-back without reading exercises
    // the same code path: the second request enqueues a second
    // response and the first response must survive.
    int qfd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    CHECK(qfd >= 0, "socket(AF_NETLINK, NETLINK_ROUTE) for queue test");
    if (qfd >= 0) {
        req.nh.nlmsg_seq = 0xabcd;
        CHECK(send(qfd, &req, sizeof(req), 0) == (ssize_t)sizeof(req),
              "first RTM_GETLINK send (queue test)");
        req.nh.nlmsg_seq = 0xabce;
        CHECK(send(qfd, &req, sizeof(req), 0) == (ssize_t)sizeof(req),
              "second RTM_GETLINK send (queue test)");

        unsigned char rb[4096];
        ssize_t r_first = read(qfd, rb, sizeof(rb));
        CHECK(r_first > 0, "first response survives second send");
        if (r_first > 0) {
            struct nlmsghdr_inl *h = (struct nlmsghdr_inl *)rb;
            CHECK(h->nlmsg_seq == 0xabcd,
                  "first read returns the first send's seq, not a clobbered queue");
        }
        ssize_t r_second = read(qfd, rb, sizeof(rb));
        CHECK(r_second > 0, "second response also queued");

        close(qfd);
    }

    close(fd);
    TEST_DONE();
}
