// SPDX-License-Identifier: MIT
#include "control.h"
#include "../../include/cmsg_next.h"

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

void check_message_faults(int fd, int packet)
{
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

void check_routes(int fd, int index, const uint8_t *gateway)
{
    struct nlmsghdr short_frame = {.nlmsg_type = RTM_GETROUTE, .nlmsg_len = NLMSG_LENGTH(1),
                                    .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP};
    CHECK(write(fd, &short_frame, sizeof(short_frame)) == sizeof(short_frame));
    char byte;
    CHECK(recv(fd, &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    route_change(fd, index, gateway, RTM_NEWROUTE);
    routes(fd, index, gateway, 1, 0, 1);
    routes(fd, index, gateway, 4, 0, 1);
    routes(fd, index, gateway, 5, RTM_F_PREFIX, 1);
    routes(fd, index, gateway, sizeof(struct rtmsg), RTM_F_CLONED, 1);
    routes(fd, index, gateway, sizeof(struct rtmsg), RTM_F_PREFIX, 0);
    route_change(fd, index, gateway, RTM_DELROUTE);
    routes(fd, index, gateway, sizeof(struct rtmsg), 0, 0);
}
