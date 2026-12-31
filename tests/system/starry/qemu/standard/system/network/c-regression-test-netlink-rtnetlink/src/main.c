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

#include <arpa/inet.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <sys/mman.h>
#include <net/if.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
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
#ifndef SOL_NETLINK
#define SOL_NETLINK 270
#endif
#define NETLINK_PKTINFO 3
#define NETLINK_ADD_MEMBERSHIP 1
#define NETLINK_DROP_MEMBERSHIP 2
#define NETLINK_LIST_MEMBERSHIPS 9
#define RTNLGRP_LINK 1
#define RTNLGRP_BRVLAN 33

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
#define RTM_NEWADDR   20
#define RTM_GETADDR   22
#define RTM_NEWLINK   16
#define RTM_NEWROUTE  24
#define RTM_GETROUTE  26
#define IFLA_IFNAME   3
#define IFLA_QDISC    6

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


}

struct route_dump_case {
    const char *name;
    size_t payload_length;
    unsigned char family;
    unsigned char table;
    unsigned int route_flags;
    int expect_default;
};

static in_addr_t check_getroute_dump(int fd, const struct route_dump_case *test) {
    static unsigned int sequence = 0x4100;
    struct {
        struct nlmsghdr_inl nh;
        struct rtmsg_inl rtm;
    } req = {0};
    const size_t request_length = NLMSG_LENGTH(test->payload_length);
    const size_t supplied_length = test->payload_length == 5 ? sizeof(req) : request_length;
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

    struct iovec payload = {.iov_base = &req, .iov_len = supplied_length};
    struct msghdr message = {.msg_iov = &payload, .msg_iovlen = 1};
    /* NetworkManager sends rtgenmsg through sendmsg; keep full-header sendto
     * coverage alongside that actual vectored request boundary. */
    ssize_t sent = test->payload_length == 1
        ? syscall(SYS_sendmsg, fd, &message, 0)
        : syscall(SYS_sendto, fd, &req, supplied_length, 0, NULL, 0);
    CHECK(sent == (ssize_t)supplied_length, "send(RTM_GETROUTE) accepts the request");
    if (sent != (ssize_t)supplied_length) {
        return INADDR_ANY;
    }

    union {
        struct nlmsghdr_inl alignment;
        unsigned char bytes[8192];
    } buf;
    int saw_default = 0;
    in_addr_t gateway = INADDR_ANY;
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
                    gateway = value;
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
        CHECK(gateway != INADDR_ANY, "default route includes RTA_GATEWAY");
        CHECK(saw_oif, "default route includes RTA_OIF");
        CHECK(saw_priority, "default route includes RTA_PRIORITY");
    }
    CHECK(saw_done, "RTM_GETROUTE dump ends with NLMSG_DONE");
    return gateway;
}

static void check_ancillary_copy_fault(int body_fault) {
    int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    CHECK(fd >= 0, "open an isolated netlink ancillary receiver");
    if (fd < 0) return;
    struct sockaddr_nl_inl address = {.nl_family = AF_NETLINK};
    CHECK_RET(bind(fd, (struct sockaddr *)&address, sizeof(address)), 0,
              "bind the ancillary receiver");
    int enabled = 1;
    CHECK_RET(setsockopt(fd, SOL_SOCKET, SO_PASSCRED, &enabled, sizeof(enabled)), 0,
              "enable ancillary credentials for the copy-boundary case");
    CHECK_RET(setsockopt(fd, SOL_NETLINK, NETLINK_PKTINFO, &enabled, sizeof(enabled)), 0,
              "enable ancillary packet info for the copy-boundary case");
    long page_size = sysconf(_SC_PAGESIZE);
    CHECK(page_size > (long)sizeof(struct cmsghdr), "obtain a usable page size");
    if (page_size <= (long)sizeof(struct cmsghdr)) { close(fd); return; }
    size_t page = (size_t)page_size;
    void *mapping = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(mapping != MAP_FAILED, "allocate the ancillary copy boundary");
    if (mapping == MAP_FAILED) { close(fd); return; }
    int protected = mprotect((char *)mapping + (body_fault ? page : 0), page, PROT_NONE);
    CHECK_RET(protected, 0, "protect the ancillary header or body page");
    if (protected != 0) { munmap(mapping, 2 * page); close(fd); return; }
    struct {
        struct nlmsghdr_inl header;
        struct ifinfomsg_inl link;
    } request = {0};
    request.header.nlmsg_len = sizeof(request);
    request.header.nlmsg_type = RTM_GETLINK;
    request.header.nlmsg_flags = NLMSG_REQUEST | NLMSG_DUMP;
    request.header.nlmsg_seq = 0x7300 + (unsigned)body_fault;
    CHECK_RET(send(fd, &request, sizeof(request), 0), sizeof(request),
              "request payload for an ancillary copy boundary");
    unsigned char first[4096], payload[4096], next[4096];
    struct iovec baseline_iov = {.iov_base = first, .iov_len = sizeof(first)};
    struct msghdr baseline = {.msg_iov = &baseline_iov, .msg_iovlen = 1};
    ssize_t expected = syscall(SYS_recvmsg, fd, &baseline, MSG_PEEK | MSG_DONTWAIT);
    CHECK(expected > 0, "peek at the queued payload before the control copy");
    struct iovec data = {.iov_base = payload, .iov_len = sizeof(payload)};
    struct msghdr message = {
        .msg_iov = &data, .msg_iovlen = 1,
        .msg_control = (char *)mapping + (body_fault ? page - sizeof(struct cmsghdr) : 0),
        .msg_controllen = CMSG_SPACE(sizeof(unsigned int)) + CMSG_SPACE(sizeof(struct ucred)),
    };
    ssize_t received = syscall(SYS_recvmsg, fd, &message, MSG_DONTWAIT);
    CHECK(received > 0 && received == expected &&
          memcmp(payload, first, (size_t)received) == 0,
          "ancillary copy failure preserves the received payload and byte count");
    CHECK(message.msg_controllen == 0 && !(message.msg_flags & MSG_CTRUNC),
          "a control copy fault neither advances control output nor reports capacity truncation");
    if (received > 0) {
        ssize_t following = recv(fd, next, sizeof(next), MSG_DONTWAIT);
        CHECK((following < 0 && errno == EAGAIN) ||
              (following > 0 && (following != received ||
               memcmp(next, payload, (size_t)received) != 0)),
              "a successful non-peek receive consumes the payload exactly once");
    }
    CHECK_RET(munmap(mapping, 2 * page), 0, "release the ancillary boundary mapping");
    close(fd);
}

static void check_kernel_sender(int fd, uid_t uid, gid_t gid) {
    const int enabled = 1;
    CHECK_RET(setsockopt(fd, SOL_SOCKET, SO_PASSCRED, &enabled, sizeof(enabled)),
              0, "enable receive credentials on route netlink");
    CHECK_RET(setsockopt(fd, SOL_NETLINK, NETLINK_PKTINFO, &enabled, sizeof(enabled)),
              0, "enable route packet info");
    int pktinfo = 0;
    socklen_t optlen = sizeof(pktinfo);
    CHECK_RET(getsockopt(fd, SOL_NETLINK, NETLINK_PKTINFO, &pktinfo, &optlen),
              0, "read back route packet info option");
    CHECK(pktinfo == 1 && optlen == sizeof(pktinfo), "route packet info is enabled");

    struct sockaddr_nl_inl sender = {0};
    unsigned char buffer[4096];
    union {
        struct cmsghdr align;
        unsigned char bytes[CMSG_SPACE(sizeof(unsigned int)) + CMSG_SPACE(sizeof(struct ucred))];
    } control = {0};
    struct iovec iov = {.iov_base = buffer, .iov_len = sizeof(buffer)};
    struct msghdr msg = {
        .msg_name = &sender,
        .msg_namelen = sizeof(sender),
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = control.bytes,
        .msg_controllen = sizeof(control.bytes),
    };
    const ssize_t count = recvmsg(fd, &msg, MSG_PEEK | MSG_DONTWAIT);
    CHECK(count > 0, "peek at a route reply");
    if (count <= 0) {
        return;
    }
    CHECK(sender.nl_family == AF_NETLINK && sender.nl_pid == 0 && sender.nl_groups == 0,
          "unicast response has the kernel sender address");
    CHECK((msg.msg_flags & MSG_CTRUNC) == 0, "packet info and credentials fit");
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    const int has_pktinfo = header && header->cmsg_level == SOL_NETLINK &&
                            header->cmsg_type == NETLINK_PKTINFO &&
                            header->cmsg_len == CMSG_LEN(sizeof(unsigned int));
    CHECK(has_pktinfo, "route reply supplies NETLINK_PKTINFO");
    if (has_pktinfo) {
        unsigned int group;
        memcpy(&group, CMSG_DATA(header), sizeof(group));
        CHECK(group == 0, "route unicast reply has packet info group zero");
        const size_t next_offset = CMSG_SPACE(sizeof(group));
        header = msg.msg_controllen >= next_offset + CMSG_LEN(sizeof(struct ucred))
            ? (struct cmsghdr *)(control.bytes + next_offset)
            : NULL;
    }
    const int has_credentials = header && header->cmsg_level == SOL_SOCKET &&
                                header->cmsg_type == SCM_CREDENTIALS &&
                                header->cmsg_len == CMSG_LEN(sizeof(struct ucred));
    CHECK(has_credentials, "route reply supplies SCM_CREDENTIALS");
    if (has_credentials) {
        struct ucred cred;
        memcpy(&cred, CMSG_DATA(header), sizeof(cred));
        CHECK(cred.pid == 0 && cred.uid == uid && cred.gid == gid,
              "route reply carries kernel credentials");
    }
}

static void test_multicast_membership(void) {
    int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    CHECK(fd >= 0, "open independent route multicast socket");
    if (fd < 0) {
        return;
    }

    int group = RTNLGRP_BRVLAN;
    CHECK_RET(setsockopt(fd, SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, &group, sizeof(group)),
              0, "subscribe above group 32 before bind");
    struct sockaddr_nl_inl addr = {.nl_family = AF_NETLINK, .nl_groups = 1};
    CHECK_RET(bind(fd, (struct sockaddr *)&addr, sizeof(addr)), 0,
              "legacy bind preserves memberships above group 32");

    unsigned int groups[2] = {0};
    socklen_t len = 0;
    CHECK_RET(getsockopt(fd, SOL_NETLINK, NETLINK_LIST_MEMBERSHIPS, NULL, &len),
              0, "query required membership bitmap length");
    CHECK(len == sizeof(groups), "route memberships occupy two 32-bit words");
    len = sizeof(groups);
    CHECK_RET(getsockopt(fd, SOL_NETLINK, NETLINK_LIST_MEMBERSHIPS, groups, &len),
              0, "read route memberships");
    CHECK(groups[0] == 1 && groups[1] == 1, "both subscriptions are visible");

    group = RTNLGRP_LINK;
    CHECK_RET(setsockopt(fd, SOL_NETLINK, NETLINK_DROP_MEMBERSHIP, &group, sizeof(group)),
              0, "drop the legacy link subscription");
    len = sizeof(addr);
    CHECK_RET(getsockname(fd, (struct sockaddr *)&addr, &len), 0, "read local route address");
    CHECK(addr.nl_groups == 0, "getsockname reflects dropping the low group only");
    len = sizeof(groups);
    CHECK_RET(getsockopt(fd, SOL_NETLINK, NETLINK_LIST_MEMBERSHIPS, groups, &len),
              0, "read updated route memberships");
    CHECK(groups[0] == 0 && groups[1] == 1, "high subscription survives dropping low group");
    close(fd);
}

static int transfer_fd(int socket_fd, int outgoing) {
    char data = 0;
    struct iovec io = {&data, sizeof(data)};
    _Alignas(struct cmsghdr) char control[CMSG_SPACE(sizeof(int))] = {0};
    struct msghdr message = {
        .msg_iov = &io, .msg_iovlen = 1,
        .msg_control = control, .msg_controllen = sizeof(control),
    };
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    if (outgoing >= 0) {
        header->cmsg_level = SOL_SOCKET;
        header->cmsg_type = SCM_RIGHTS;
        header->cmsg_len = CMSG_LEN(sizeof(int));
        memcpy(CMSG_DATA(header), &outgoing, sizeof(int));
        return sendmsg(socket_fd, &message, MSG_NOSIGNAL) == 1 ? 0 : -1;
    }
    if (recvmsg(socket_fd, &message, 0) != 1)
        return -1;
    header = CMSG_FIRSTHDR(&message);
    if (!header || header->cmsg_level != SOL_SOCKET || header->cmsg_type != SCM_RIGHTS ||
        header->cmsg_len != CMSG_LEN(sizeof(int)))
        return -1;
    int received;
    memcpy(&received, CMSG_DATA(header), sizeof(int));
    return received;
}

static int dump_has_interface(int fd, unsigned short type, int index) {
    struct {
        struct nlmsghdr_inl nh;
        struct ifinfomsg_inl info;
    } request = {
        .nh = {.nlmsg_len = sizeof(request), .nlmsg_type = type,
               .nlmsg_flags = NLMSG_REQUEST | NLMSG_DUMP, .nlmsg_seq = type},
        .info = {.ifi_family = type == RTM_GETADDR ? AF_INET : AF_UNSPEC},
    };
    if (send(fd, &request, sizeof(request), 0) != sizeof(request))
        return -1;
    int found = 0;
    for (;;) {
        _Alignas(struct nlmsghdr_inl) char buf[8192];
        struct pollfd ready = {.fd = fd, .events = POLLIN};
        if (poll(&ready, 1, 2000) != 1)
            return -1;
        int len = recv(fd, buf, sizeof(buf), MSG_DONTWAIT);
        if (len <= 0)
            return -1;
        for (struct nlmsghdr_inl *nh = (void *)buf; NLMSG_OK(nh, len); nh = NLMSG_NEXT(nh, len)) {
            if (nh->nlmsg_seq != type)
                return -1;
            if (nh->nlmsg_type == NLMSG_DONE)
                return found;
            if (nh->nlmsg_type != (type == RTM_GETADDR ? RTM_NEWADDR : RTM_NEWLINK) ||
                nh->nlmsg_len < NLMSG_LENGTH(8))
                return -1;
            /* Both ifinfomsg and ifaddrmsg place the interface index at byte 4. */
            int id;
            memcpy(&id, (char *)NLMSG_DATA(nh) + 4, sizeof(id));
            found |= id == index;
        }
    }
}

static void check_route_socket(int fd, int index, int visible) {
    CHECK(fd >= 0, "obtain route socket");
    if (fd < 0)
        return;
    CHECK_RET(dump_has_interface(fd, RTM_GETLINK, index), visible, "link follows socket namespace");
    CHECK_RET(dump_has_interface(fd, RTM_GETADDR, index), visible, "address follows socket namespace");
    struct route_dump_case route = {"socket namespace", sizeof(struct rtmsg_inl), AF_INET, 0, 0, visible};
    check_getroute_dump(fd, &route);
}

/* A file opened before unshare keeps its network, even on the first read. */
static void check_proc_dev(int fd, const char *name, int visible, const char *description) {
    FILE *file = fd < 0 ? NULL : fdopen(fd, "r");
    if (!file) {
        CHECK(0, description);
        if (fd >= 0)
            close(fd);
        return;
    }
    char line[512];
    int loopback = 0, found = 0;
    while (fgets(line, sizeof(line), file)) {
        char *colon = strchr(line, ':');
        if (colon) {
            *colon = '\0';
            const char *iface = line + strspn(line, " \t");
            loopback |= !strcmp(iface, "lo");
            found |= !strcmp(iface, name);
        }
    }
    CHECK(!ferror(file) && loopback && found == visible, description);
    CHECK_RET(fclose(file), 0, "close proc net dev");
}

static int arp_has_gateway(const char *path, const char *gateway) {
    FILE *arp = fopen(path, "r");
    if (!arp)
        return -1;
    char line[512], ip[INET_ADDRSTRLEN];
    unsigned int flags;
    int found = 0;
    while (fgets(line, sizeof(line), arp)) {
        if (sscanf(line, "%15s %*s %x", ip, &flags) == 2 &&
            !strcmp(ip, gateway) && (flags & 0x2)) {
            found = 1;
            break;
        }
    }
    if (ferror(arp))
        found = -1;
    fclose(arp);
    return found;
}

/* Resolve the route's next hop even when the test starts with a cold cache. */
static int resolve_gateway(int ip, int route, char *gateway) {
    const struct route_dump_case request = {"ARP gateway", sizeof(struct rtmsg_inl), AF_INET, 0, 0, 1};
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_port = htons(9)};
    addr.sin_addr.s_addr = check_getroute_dump(route, &request);
    if (addr.sin_addr.s_addr == INADDR_ANY ||
        !inet_ntop(AF_INET, &addr.sin_addr, gateway, INET_ADDRSTRLEN))
        return 0;
    if (sendto(ip, "x", 1, 0, (struct sockaddr *)&addr, sizeof(addr)) != 1)
        return 0;
    for (int i = 0; i < 100; i++) {
        int found = arp_has_gateway("/proc/net/arp", gateway);
        if (found != 0)
            return found > 0;
        usleep(10000);
    }
    return 0;
}

static void check_proc_net(int old_dev, const char *name, const char *gateway) {
    char link[32] = {0};
    CHECK(syscall(SYS_readlinkat, AT_FDCWD, "/proc/net", link, sizeof(link)) == 8 &&
          !memcmp(link, "self/net", 8), "/proc/net links to self/net");
    check_proc_dev(old_dev, name, 1, "open dev retains the original network");
    check_proc_dev(syscall(SYS_openat, AT_FDCWD, "/proc/net/dev", O_RDONLY, 0),
                   name, 0, "new proc net dev hides the original interface");
    char parent[64];
    snprintf(parent, sizeof(parent), "/proc/%d/net/dev", getppid());
    check_proc_dev(syscall(SYS_openat, AT_FDCWD, parent, O_RDONLY, 0),
                   name, 1, "parent dev shows the target network");
    snprintf(parent, sizeof(parent), "/proc/%d/net/arp", getppid());
    CHECK_RET(arp_has_gateway(parent, gateway), 1, "parent ARP retains the resolved gateway");
    FILE *arp = fopen("/proc/net/arp", "r");
    char line[512];
    CHECK(arp && fgets(line, sizeof(line), arp) && strstr(line, "IP address") &&
          !fgets(line, sizeof(line), arp) && feof(arp), "fresh network has an empty ARP table");
    if (arp)
        fclose(arp);
    FILE *snmp = fopen("/proc/net/snmp", "r");
    int tcp = 0, udp = 0;
    while (snmp && fgets(line, sizeof(line), snmp)) {
        tcp |= !strncmp(line, "Tcp:", 4);
        udp |= !strncmp(line, "Udp:", 4);
    }
    CHECK(snmp && !ferror(snmp) && tcp && udp, "proc net snmp lists TCP and UDP");
    if (snmp)
        fclose(snmp);
}

static void check_socket_namespace(int channel) {
    int old_ip = socket(AF_INET, SOCK_DGRAM, 0);
    int old_route = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    struct ifreq addresses[16] = {0};
    struct ifconf query = {.ifc_len = sizeof(addresses), .ifc_req = addresses};
    CHECK_RET(ioctl(old_ip, SIOCGIFCONF, &query), 0, "enumerate original IPv4 interfaces");
    struct ifreq ifr = {0};
    for (int i = 0; i < query.ifc_len / (int)sizeof(ifr); i++) {
        if (strcmp(addresses[i].ifr_name, "lo") != 0) {
            ifr = addresses[i];
            break;
        }
    }
    CHECK(ifr.ifr_name[0], "original namespace has a non-loopback IPv4 interface");
    char gateway[INET_ADDRSTRLEN];
    CHECK(resolve_gateway(old_ip, old_route, gateway), "original ARP contains the resolved gateway");
    if (__fail)
        return;
    int old_dev = syscall(SYS_openat, AT_FDCWD, "/proc/net/dev", O_RDONLY, 0);
    CHECK_RET(syscall(SYS_unshare, CLONE_NEWNET), 0, "enter a new network namespace");
    if (__fail)
        return;
    check_proc_net(old_dev, ifr.ifr_name, gateway);
    int new_ip = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK_RET(ioctl(old_ip, SIOCGIFINDEX, &ifr), 0, "old IP socket retains interface");
    int index = ifr.ifr_ifindex;
    CHECK_RET(ioctl(old_ip, SIOCGIFADDR, &ifr), 0, "old IP socket retains address");
    CHECK_ERR(ioctl(new_ip, SIOCGIFINDEX, &ifr), ENODEV, "new IP socket hides interface");
    CHECK_ERR(ioctl(new_ip, SIOCGIFADDR, &ifr), ENODEV, "new IP socket hides address");
    check_route_socket(old_route, index, 1);
    check_route_socket(socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), index, 0);
    check_route_socket(transfer_fd(channel, -1), index, 1);
}

static void test_socket_namespace(void) {
    int pair[2];
    int result = socketpair(AF_UNIX, SOCK_STREAM, 0, pair);
    CHECK_RET(result, 0, "create descriptor channel");
    if (result != 0)
        return;
    fflush(NULL);
    pid_t child = fork();
    if (child == 0) {
        close(pair[0]);
        __fail = 0;
        check_socket_namespace(pair[1]);
        fflush(NULL);
        _exit(__fail != 0);
    }
    close(pair[1]);
    CHECK(child > 0, "fork network namespace receiver");
    if (child > 0) {
        int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
        CHECK(fd >= 0 && transfer_fd(pair[0], fd) == 0, "send parent's route socket");
        if (fd >= 0)
            close(fd);
    }
    close(pair[0]);
    if (child > 0) {
        int status;
        CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "old, new and received sockets use their creation namespaces");
    }
}

int main(void) {
    TEST_START("netlink rtnetlink");
    check_ancillary_copy_fault(0);
    check_ancillary_copy_fault(1);
    test_multicast_membership();
    test_socket_namespace();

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

    check_kernel_sender(fd, 0, 0);
    for (socklen_t length = 0; length <= sizeof(int); length++) {
        unsigned char value[sizeof(int) + 1];
        memset(value, 0xa5, sizeof(value));
        socklen_t actual = length;
        CHECK_RET(syscall(SYS_getsockopt, fd, SOL_SOCKET, SO_PASSCRED,
                          value, &actual), 0, "SO_PASSCRED accepts a short output");
        CHECK(actual == length, "SO_PASSCRED reports the copied length");
        const int enabled = 1;
        CHECK(memcmp(value, &enabled, length) == 0 && value[length] == 0xa5,
              "SO_PASSCRED copies only the requested bytes");
    }
    fflush(NULL);
    const pid_t child = fork();
    CHECK(child >= 0, "fork credential namespace observer");
    if (child == 0) {
        __fail = 0;
        CHECK_RET(syscall(SYS_unshare, CLONE_NEWUSER), 0,
                  "enter an unmapped user namespace");
        check_kernel_sender(fd, 65534, 65534);
        fflush(NULL);
        _exit(__fail ? 1 : 0);
    }
    if (child > 0) {
        int status = 0;
        CHECK_RET(waitpid(child, &status, 0), child, "reap namespace observer");
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "unmapped receiver sees overflow kernel credentials");
    }

    _Alignas(struct nlmsghdr_inl) char buf[4096];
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
            CHECK(nh->nlmsg_len >= NLMSG_LENGTH(sizeof(struct ifinfomsg_inl)),
                  "RTM_NEWLINK includes its fixed interface header");
            if (nh->nlmsg_len < NLMSG_LENGTH(sizeof(struct ifinfomsg_inl))) {
                continue;
            }
            struct ifinfomsg_inl *ifi = NLMSG_DATA(nh);
            int len = (int)nh->nlmsg_len - NLMSG_LENGTH(sizeof(*ifi));
            int saw_qdisc = 0;
            for (struct rtattr_inl *attr = IFLA_RTA(ifi); RTA_OK(attr, len);
                 attr = RTA_NEXT(attr, len)) {
                if (attr->rta_type == IFLA_IFNAME || attr->rta_type == IFLA_QDISC) {
                    const unsigned char *text = RTA_DATA(attr);
                    size_t size = attr->rta_len - RTA_LENGTH(0);
                    size_t maximum = attr->rta_type == IFLA_IFNAME ? 16 : 32;
                    /* Linux nla_put_string includes NUL in rta_len.
                     * NM1.46's NLA_STRING policy checks this final payload
                     * byte; alignment padding is outside the attribute. */
                    int valid = size > 0 && size <= maximum && text[size - 1] == 0;
                    CHECK(valid, "link string terminator is inside its attribute length");
                    if (attr->rta_type == IFLA_IFNAME && valid &&
                        strcmp((const char *)text, "lo") == 0) {
                        saw_lo = 1;
                    }
                    if (attr->rta_type == IFLA_QDISC) {
                        saw_qdisc = 1;
                        printf("RTNL_QDISC ifindex=%d payload_len=%zu last_byte=%u valid=%d\n",
                               ifi->ifi_index, size, size ? text[size - 1] : 0, valid);
                    }
                }
            }
            CHECK(saw_qdisc, "RTM_NEWLINK retains the queue discipline attribute");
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
        {"partial rtmsg ignores trailing datagram bytes", 5, AF_INET_INL, 255, 0, 1},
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

        _Alignas(struct nlmsghdr_inl) unsigned char rb[4096];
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
