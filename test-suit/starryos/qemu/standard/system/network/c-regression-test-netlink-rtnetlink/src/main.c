// SPDX-License-Identifier: GPL-2.0
//
// AF_NETLINK / NETLINK_ROUTE smoke test.  Verifies the basic socket
// shape and that RTM_GETLINK / RTM_GETROUTE return multipart dump responses
// instead of silently accepting requests without reporting kernel state.
//
// We inline the netlink uapi structs because musl does not ship
// <linux/netlink.h> / <linux/rtnetlink.h>.

#define _GNU_SOURCE
#include "test_framework.h"

#include <fcntl.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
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
#define NLMSG_ACK     0x04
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
#define RTM_F_CLONED  0x200
#define RTM_F_PREFIX  0x800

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

static void check_route_frame_bounds(int fd) {
    const struct {
        const char *name;
        size_t supplied;
        unsigned int declared;
    } frames[] = {
        {"truncated netlink header", sizeof(struct nlmsghdr_inl) - 1,
         sizeof(struct nlmsghdr_inl) + sizeof(struct rtmsg_inl)},
        {"declared frame exceeds datagram", NLMSG_LENGTH(1),
         sizeof(struct nlmsghdr_inl) + sizeof(struct rtmsg_inl)},
        {"missing route family", sizeof(struct nlmsghdr_inl),
         sizeof(struct nlmsghdr_inl)},
    };
    for (size_t i = 0; i < sizeof(frames) / sizeof(frames[0]); i++) {
        struct {
            struct nlmsghdr_inl header;
            struct rtmsg_inl route;
        } request = {0};
        request.header.nlmsg_len = frames[i].declared;
        request.header.nlmsg_type = RTM_GETROUTE;
        request.header.nlmsg_flags = NLMSG_REQUEST | NLMSG_DUMP;
        request.header.nlmsg_seq = 0x4000 + (unsigned int)i;
        request.route.rtm_family = AF_INET_INL;
        printf("route frame %s: supplied=%zu declared=%u\n", frames[i].name,
               frames[i].supplied, frames[i].declared);
        CHECK_RET(syscall(SYS_sendto, fd, &request, frames[i].supplied, 0, NULL, 0),
                  (ssize_t)frames[i].supplied,
                  "netlink send consumes an incomplete frame without parsing it");
        struct pollfd ready = {.fd = fd, .events = POLLIN};
        int result = poll(&ready, 1, 0);
        CHECK(result == 0, "incomplete route frame does not enqueue a reply");
        if (result > 0) {
            unsigned char discard[8192];
            (void)syscall(SYS_recvfrom, fd, discard, sizeof(discard), MSG_DONTWAIT,
                          NULL, NULL);
        }
    }

    struct nlmsghdr_inl empty = {
        .nlmsg_len = sizeof(empty),
        .nlmsg_type = RTM_GETROUTE,
        .nlmsg_flags = NLMSG_REQUEST | NLMSG_DUMP | NLMSG_ACK,
        .nlmsg_seq = 0x4003,
    };
    CHECK_RET(syscall(SYS_sendto, fd, &empty, sizeof(empty), 0, NULL, 0),
              sizeof(empty), "send a family-less route request with ACK");
    struct pollfd ready = {.fd = fd, .events = POLLIN};
    int result = poll(&ready, 1, 2000);
    CHECK(result == 1 && (ready.revents & POLLIN),
          "a family-less request still receives its requested ACK");
    if (result == 1 && (ready.revents & POLLIN)) {
        union {
            struct nlmsghdr_inl alignment;
            unsigned char bytes[256];
        } reply;
        ssize_t count = syscall(SYS_recvfrom, fd, reply.bytes, sizeof(reply.bytes),
                                MSG_DONTWAIT, NULL, NULL);
        CHECK(count >= (ssize_t)NLMSG_LENGTH(sizeof(int)), "ACK contains its result");
        if (count >= (ssize_t)NLMSG_LENGTH(sizeof(int))) {
            struct nlmsghdr_inl *header = (struct nlmsghdr_inl *)reply.bytes;
            int error;
            memcpy(&error, NLMSG_DATA(header), sizeof(error));
            CHECK(header->nlmsg_type == NLMSG_ERROR && error == 0 &&
                  header->nlmsg_seq == empty.nlmsg_seq,
                  "family-less route request is ignored with a successful ACK");
        }
    }
}

struct route_dump_case {
    const char *name;
    size_t payload_length;
    unsigned char family;
    unsigned char table;
    unsigned int route_flags;
    int expect_default;
};

static void check_getroute_dump(int fd, const struct route_dump_case *test) {
    static unsigned int sequence = 0x4100;
    struct {
        struct nlmsghdr_inl nh;
        struct rtmsg_inl rtm;
    } req = {0};
    const size_t request_length = NLMSG_LENGTH(test->payload_length);
    req.nh.nlmsg_len = request_length;
    req.nh.nlmsg_type = RTM_GETROUTE;
    req.nh.nlmsg_flags = NLMSG_REQUEST | NLMSG_DUMP;
    req.nh.nlmsg_seq = ++sequence;
    req.rtm.rtm_family = test->family;
    req.rtm.rtm_table = test->table;
    req.rtm.rtm_flags = test->route_flags;
    printf("route dump %s: payload=%zu family=%u table=%u flags=%u\n",
           test->name, test->payload_length, test->family, test->table,
           test->route_flags);

    struct iovec payload = {.iov_base = &req, .iov_len = request_length};
    struct msghdr message = {.msg_iov = &payload, .msg_iovlen = 1};
    /* NetworkManager sends rtgenmsg through sendmsg; keep full-header sendto
     * coverage alongside that actual vectored request boundary. */
    ssize_t sent = test->payload_length == 1
        ? syscall(SYS_sendmsg, fd, &message, 0)
        : syscall(SYS_sendto, fd, &req, request_length, 0, NULL, 0);
    CHECK(sent == (ssize_t)request_length, "send(RTM_GETROUTE) accepts the request");
    if (sent != (ssize_t)request_length) {
        return;
    }

    union {
        struct nlmsghdr_inl alignment;
        unsigned char bytes[8192];
    } buf;
    int saw_default = 0;
    int saw_gateway = 0;
    int saw_oif = 0;
    int saw_priority = 0;
    int saw_done = 0;
    int saw_error = 0;
    for (int batch = 0; batch < 16 && !saw_done && !saw_error; batch++) {
        struct pollfd ready = {.fd = fd, .events = POLLIN};
        int result = poll(&ready, 1, 2000);
        CHECK(result == 1 && (ready.revents & POLLIN), "route dump response becomes readable");
        if (result != 1 || !(ready.revents & POLLIN)) {
            break;
        }
        ssize_t n = syscall(SYS_recvfrom, fd, buf.bytes, sizeof(buf.bytes),
                            MSG_DONTWAIT, NULL, NULL);
        CHECK(n > 0, "read(RTM_GETROUTE response) returns data");
        if (n <= 0) {
            break;
        }
        int remaining = (int)n;
        for (struct nlmsghdr_inl *nh = (struct nlmsghdr_inl *)buf.bytes;
             NLMSG_OK(nh, remaining); nh = NLMSG_NEXT(nh, remaining)) {
            CHECK(nh->nlmsg_seq == sequence, "route dump preserves the request sequence");
            if (nh->nlmsg_type == NLMSG_DONE) {
                saw_done = 1;
                break;
            }
            if (nh->nlmsg_type == NLMSG_ERROR) {
                int error = 0;
                if (nh->nlmsg_len >= NLMSG_LENGTH(sizeof(error))) {
                    memcpy(&error, NLMSG_DATA(nh), sizeof(error));
                }
                printf("route dump %s: NLMSG_ERROR=%d\n", test->name, error);
                saw_error = 1;
                break;
            }
            if (nh->nlmsg_type != RTM_NEWROUTE) {
                continue;
            }
            CHECK(nh->nlmsg_len >= NLMSG_LENGTH(sizeof(struct rtmsg_inl)),
                  "route reply contains a complete route header");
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
    CHECK(!saw_error, "a legacy route dump is not rejected with NLMSG_ERROR");
    CHECK(saw_default == test->expect_default,
          "route dump applies legacy default-route selection");
    if (test->expect_default) {
        CHECK(saw_gateway, "default route includes RTA_GATEWAY");
        CHECK(saw_oif, "default route includes RTA_OIF");
        CHECK(saw_priority, "default route includes RTA_PRIORITY");
    }
    CHECK(saw_done, "RTM_GETROUTE dump ends with NLMSG_DONE");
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

    check_route_frame_bounds(fd);

    /* Fresh netlink sockets use Linux's non-strict dump contract. A family
     * byte is sufficient; optional rtmsg fields only supply legacy flags. */
    const struct route_dump_case routes[] = {
        {"full IPv4", sizeof(struct rtmsg_inl), AF_INET_INL, 0, 0, 1},
        {"rtgenmsg IPv4", 1, AF_INET_INL, 0, 0, 1},
        {"rtgenmsg all families", 1, AF_UNSPEC, 0, 0, 1},
        {"padded family header", 4, AF_INET_INL, 0, 0, 1},
        {"legacy table field is not a filter", sizeof(struct rtmsg_inl),
         AF_INET_INL, 255, 0, 1},
        {"prefix dump excludes IPv4 routes", sizeof(struct rtmsg_inl),
         AF_INET_INL, 0, RTM_F_PREFIX, 0},
        {"legacy cloned flag preserves ordinary routes", sizeof(struct rtmsg_inl),
         AF_INET_INL, 0, RTM_F_CLONED, 1},
    };
    for (size_t i = 0; i < sizeof(routes) / sizeof(routes[0]); i++) {
        check_getroute_dump(fd, &routes[i]);
    }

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
