#include "test_framework.h"

#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <unistd.h>

static int make_bound_udp(struct sockaddr_in *out_addr)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(fd >= 0, "create UDP socket");
    if (fd < 0)
        return -1;

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port = 0;

    errno = 0;
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        CHECK(0, "bind UDP socket to loopback");
        close(fd);
        return -1;
    }
    CHECK(1, "bind UDP socket to loopback");

    socklen_t len = sizeof(addr);
    errno = 0;
    if (getsockname(fd, (struct sockaddr *)&addr, &len) != 0) {
        CHECK(0, "getsockname UDP socket");
        close(fd);
        return -1;
    }
    CHECK(1, "getsockname UDP socket");

    *out_addr = addr;
    return fd;
}

static void send_datagram(int fd, const char *data, size_t len,
                          const struct sockaddr_in *dest, const char *label)
{
    CHECK_RET(sendto(fd, data, len, 0, (const struct sockaddr *)dest,
                     sizeof(*dest)),
              (long)len, label);
}

static void expect_eagain_recvfrom(int fd, const char *label)
{
    char buf[64];
    struct sockaddr_in from;
    socklen_t from_len = sizeof(from);
    CHECK_ERR(recvfrom(fd, buf, sizeof(buf), MSG_DONTWAIT,
                       (struct sockaddr *)&from, &from_len),
              EAGAIN, label);
}

static void expect_eagain_recvmsg(int fd, const char *label)
{
    char buf[64];
    struct sockaddr_in from;
    struct iovec iov = {
        .iov_base = buf,
        .iov_len = sizeof(buf),
    };
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_name = &from;
    msg.msg_namelen = sizeof(from);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    CHECK_ERR(recvmsg(fd, &msg, MSG_DONTWAIT), EAGAIN, label);
}

static void init_recvmsg(struct msghdr *msg, struct iovec *iov, char *buf,
                         size_t buf_len, struct sockaddr_in *from)
{
    memset(buf, 0, buf_len);
    memset(from, 0, sizeof(*from));
    iov->iov_base = buf;
    iov->iov_len = buf_len;
    memset(msg, 0, sizeof(*msg));
    msg->msg_name = from;
    msg->msg_namelen = sizeof(*from);
    msg->msg_iov = iov;
    msg->msg_iovlen = 1;
}

static void run_connected_peer_filter_test(void)
{
    struct sockaddr_in addr_srv, addr_a, addr_b, addr_unconn;
    struct sockaddr_in addr_msg, addr_mmsg, addr_ep;
    int srv = -1, peer_a = -1, peer_b = -1, unconn = -1;
    int msg_sock = -1, mmsg_sock = -1, ep_sock = -1, epfd = -1;

    srv = make_bound_udp(&addr_srv);
    if (srv < 0)
        goto cleanup;
    peer_a = make_bound_udp(&addr_a);
    if (peer_a < 0)
        goto cleanup;
    peer_b = make_bound_udp(&addr_b);
    if (peer_b < 0)
        goto cleanup;
    unconn = make_bound_udp(&addr_unconn);
    if (unconn < 0)
        goto cleanup;
    msg_sock = make_bound_udp(&addr_msg);
    if (msg_sock < 0)
        goto cleanup;
    mmsg_sock = make_bound_udp(&addr_mmsg);
    if (mmsg_sock < 0)
        goto cleanup;
    ep_sock = make_bound_udp(&addr_ep);
    if (ep_sock < 0)
        goto cleanup;

    CHECK_RET(connect(srv, (struct sockaddr *)&addr_a, sizeof(addr_a)), 0,
              "connect srv to peer_a");

    /* 1. Rogue sender must not be received via recvfrom(&from) or poll(). */
    send_datagram(peer_b, "rogue1", 6, &addr_srv,
                  "send rogue1 from non-peer");
    struct pollfd pfd = { .fd = srv, .events = POLLIN };
    CHECK_RET(poll(&pfd, 1, 500), 0,
              "rogue datagram does not make poll readable");
    CHECK(pfd.revents == 0, "rogue datagram leaves poll revents empty");
    expect_eagain_recvfrom(srv, "recvfrom(&from) rejects rogue1");

    /* 2. Rogue followed by valid peer_a: MSG_PEEK and recvfrom yield valid packet. */
    send_datagram(peer_b, "rogue2", 6, &addr_srv,
                  "send rogue2 from non-peer");
    send_datagram(peer_a, "good2", 5, &addr_srv, "send good2 from peer_a");
    pfd.revents = 0;
    CHECK_RET(poll(&pfd, 1, 500), 1, "valid datagram makes poll readable");
    CHECK((pfd.revents & POLLIN) != 0, "valid datagram reports POLLIN");

    char buf[64];
    struct sockaddr_in from;
    socklen_t from_len;
    memset(buf, 0, sizeof(buf));
    memset(&from, 0, sizeof(from));
    from_len = sizeof(from);
    CHECK_RET(recvfrom(srv, buf, sizeof(buf), MSG_PEEK | MSG_DONTWAIT,
                       (struct sockaddr *)&from, &from_len),
              5, "MSG_PEEK skips rogue and returns good2");
    CHECK(memcmp(buf, "good2", 5) == 0, "MSG_PEEK payload is good2");
    CHECK(from.sin_addr.s_addr == addr_a.sin_addr.s_addr &&
          from.sin_port == addr_a.sin_port,
          "MSG_PEEK source is peer_a");

    memset(buf, 0, sizeof(buf));
    memset(&from, 0, sizeof(from));
    from_len = sizeof(from);
    CHECK_RET(recvfrom(srv, buf, sizeof(buf), MSG_DONTWAIT,
                       (struct sockaddr *)&from, &from_len),
              5, "recvfrom skips rogue and returns good2");
    CHECK(memcmp(buf, "good2", 5) == 0, "recvfrom payload is good2");
    CHECK(from.sin_addr.s_addr == addr_a.sin_addr.s_addr &&
          from.sin_port == addr_a.sin_port,
          "recvfrom source is peer_a");
    expect_eagain_recvfrom(srv, "after draining good2");

    /* 3. Re-connect retains already queued datagrams (Linux sk_receive_queue)
     * and switches the ingress filter to peer_b. */
    send_datagram(peer_a, "queued_a", 8, &addr_srv,
                  "send queued_a from peer_a before reconnect");
    pfd = (struct pollfd){ .fd = srv, .events = POLLIN };
    CHECK_RET(poll(&pfd, 1, 500), 1,
              "pre-reconnect datagram makes poll readable");
    CHECK((pfd.revents & POLLIN) != 0,
          "pre-reconnect datagram reports POLLIN");

    CHECK_RET(connect(srv, (struct sockaddr *)&addr_b, sizeof(addr_b)), 0,
              "reconnect srv to peer_b");

    pfd.revents = 0;
    CHECK_RET(poll(&pfd, 1, 500), 1,
              "retained pre-reconnect datagram keeps poll readable after connect");
    CHECK((pfd.revents & POLLIN) != 0,
          "retained pre-reconnect datagram reports POLLIN after connect");

    memset(buf, 0, sizeof(buf));
    CHECK_RET(recv(srv, buf, sizeof(buf), MSG_PEEK | MSG_DONTWAIT), 8,
              "MSG_PEEK reads retained pre-reconnect datagram");
    CHECK(memcmp(buf, "queued_a", 8) == 0,
          "MSG_PEEK payload is retained queued_a");

    memset(buf, 0, sizeof(buf));
    memset(&from, 0, sizeof(from));
    from_len = sizeof(from);
    CHECK_RET(recvfrom(srv, buf, sizeof(buf), MSG_DONTWAIT,
                       (struct sockaddr *)&from, &from_len),
              8, "recvfrom reads retained pre-reconnect datagram");
    CHECK(memcmp(buf, "queued_a", 8) == 0,
          "recvfrom payload is retained queued_a");
    CHECK(from.sin_addr.s_addr == addr_a.sin_addr.s_addr &&
          from.sin_port == addr_a.sin_port,
          "retained pre-reconnect source is peer_a");
    expect_eagain_recvfrom(srv, "after draining retained pre-reconnect datagram");

    send_datagram(peer_a, "stale_a", 7, &addr_srv,
                  "send stale_a from old peer");
    send_datagram(peer_b, "new_b", 5, &addr_srv, "send new_b from new peer");
    pfd.revents = 0;
    CHECK_RET(poll(&pfd, 1, 500), 1,
              "reconnect valid datagram makes poll readable");
    CHECK((pfd.revents & POLLIN) != 0,
          "reconnect valid datagram reports POLLIN");

    memset(buf, 0, sizeof(buf));
    CHECK_RET(recv(srv, buf, sizeof(buf), MSG_PEEK | MSG_DONTWAIT), 5,
              "MSG_PEEK reads new_b and ignores stale_a");
    CHECK(memcmp(buf, "new_b", 5) == 0,
          "reconnect MSG_PEEK payload is new_b");

    memset(buf, 0, sizeof(buf));
    memset(&from, 0, sizeof(from));
    from_len = sizeof(from);
    CHECK_RET(recvfrom(srv, buf, sizeof(buf), MSG_DONTWAIT,
                       (struct sockaddr *)&from, &from_len),
              5, "reconnect accepts new_b and ignores stale_a");
    CHECK(memcmp(buf, "new_b", 5) == 0, "reconnect payload is new_b");
    CHECK(from.sin_addr.s_addr == addr_b.sin_addr.s_addr &&
          from.sin_port == addr_b.sin_port,
          "reconnect source is peer_b");
    expect_eagain_recvfrom(srv, "after draining new_b");

    /* 4. Unconnected socket still receives from any sender. */
    send_datagram(peer_a, "u_a", 3, &addr_unconn,
                  "send u_a to unconnected socket");
    send_datagram(peer_b, "u_b", 3, &addr_unconn,
                  "send u_b to unconnected socket");
    pfd = (struct pollfd){ .fd = unconn, .events = POLLIN };
    CHECK_RET(poll(&pfd, 1, 500), 1, "unconnected socket becomes readable");
    CHECK((pfd.revents & POLLIN) != 0,
          "unconnected socket reports POLLIN");

    memset(buf, 0, sizeof(buf));
    memset(&from, 0, sizeof(from));
    from_len = sizeof(from);
    CHECK_RET(recvfrom(unconn, buf, sizeof(buf), MSG_DONTWAIT,
                       (struct sockaddr *)&from, &from_len),
              3, "unconnected socket receives first datagram");
    int first_is_a = from.sin_addr.s_addr == addr_a.sin_addr.s_addr &&
                     from.sin_port == addr_a.sin_port &&
                     memcmp(buf, "u_a", 3) == 0;
    int first_is_b = from.sin_addr.s_addr == addr_b.sin_addr.s_addr &&
                     from.sin_port == addr_b.sin_port &&
                     memcmp(buf, "u_b", 3) == 0;
    CHECK(first_is_a || first_is_b,
          "unconnected first datagram comes from a bound peer");

    pfd.revents = 0;
    CHECK_RET(poll(&pfd, 1, 500), 1,
              "unconnected socket has second datagram readable");
    CHECK((pfd.revents & POLLIN) != 0,
          "unconnected second datagram reports POLLIN");
    memset(buf, 0, sizeof(buf));
    memset(&from, 0, sizeof(from));
    from_len = sizeof(from);
    CHECK_RET(recvfrom(unconn, buf, sizeof(buf), MSG_DONTWAIT,
                       (struct sockaddr *)&from, &from_len),
              3, "unconnected socket receives second datagram");
    int second_is_a = from.sin_addr.s_addr == addr_a.sin_addr.s_addr &&
                      from.sin_port == addr_a.sin_port &&
                      memcmp(buf, "u_a", 3) == 0;
    int second_is_b = from.sin_addr.s_addr == addr_b.sin_addr.s_addr &&
                      from.sin_port == addr_b.sin_port &&
                      memcmp(buf, "u_b", 3) == 0;
    CHECK((first_is_a && second_is_b) || (first_is_b && second_is_a),
          "unconnected socket receives from both peers");
    expect_eagain_recvfrom(unconn, "after draining unconnected datagrams");

    /* 5. recvmsg with msg_name filters by connected peer. */
    CHECK_RET(connect(msg_sock, (struct sockaddr *)&addr_a, sizeof(addr_a)), 0,
              "connect recvmsg socket to peer_a");
    send_datagram(peer_b, "rogue_ms", 8, &addr_msg,
                  "send rogue datagram to recvmsg socket");
    expect_eagain_recvmsg(msg_sock,
                          "recvmsg(msg_name) rejects rogue from non-peer");

    send_datagram(peer_a, "msg_a", 5, &addr_msg,
                  "send valid datagram to recvmsg socket");
    pfd = (struct pollfd){ .fd = msg_sock, .events = POLLIN };
    CHECK_RET(poll(&pfd, 1, 500), 1,
              "recvmsg socket becomes readable for valid peer");
    CHECK((pfd.revents & POLLIN) != 0,
          "recvmsg socket reports POLLIN for valid peer");

    struct iovec iov;
    struct msghdr msg;
    struct sockaddr_in msg_from;
    init_recvmsg(&msg, &iov, buf, sizeof(buf), &msg_from);
    CHECK_RET(recvmsg(msg_sock, &msg, MSG_DONTWAIT), 5,
              "recvmsg(msg_name) accepts valid datagram from peer_a");
    CHECK(memcmp(buf, "msg_a", 5) == 0, "recvmsg payload is msg_a");
    CHECK(msg_from.sin_addr.s_addr == addr_a.sin_addr.s_addr &&
          msg_from.sin_port == addr_a.sin_port,
          "recvmsg msg_name matches peer_a");
    expect_eagain_recvmsg(msg_sock, "after draining recvmsg datagram");

    /* 6. recvmmsg filters by connected peer and returns exactly one message. */
    CHECK_RET(connect(mmsg_sock, (struct sockaddr *)&addr_a, sizeof(addr_a)), 0,
              "connect recvmmsg socket to peer_a");
    send_datagram(peer_b, "rogue_mm", 8, &addr_mmsg,
                  "send rogue datagram to recvmmsg socket");
    send_datagram(peer_a, "mm_a1", 5, &addr_mmsg,
                  "send valid datagram to recvmmsg socket");
    pfd = (struct pollfd){ .fd = mmsg_sock, .events = POLLIN };
    CHECK_RET(poll(&pfd, 1, 500), 1,
              "recvmmsg socket becomes readable for valid peer");
    CHECK((pfd.revents & POLLIN) != 0,
          "recvmmsg socket reports POLLIN for valid peer");

    char mmsg_buf[2][64];
    struct sockaddr_in mmsg_from[2];
    struct iovec mmsg_iov[2];
    struct mmsghdr mmsg_vec[2];
    memset(mmsg_vec, 0, sizeof(mmsg_vec));
    for (int i = 0; i < 2; i++) {
        init_recvmsg(&mmsg_vec[i].msg_hdr, &mmsg_iov[i], mmsg_buf[i],
                     sizeof(mmsg_buf[i]), &mmsg_from[i]);
    }
    CHECK_RET(recvmmsg(mmsg_sock, mmsg_vec, 2, MSG_DONTWAIT, NULL), 1,
              "recvmmsg returns only the valid peer datagram");
    CHECK(mmsg_vec[0].msg_len == 5 && memcmp(mmsg_buf[0], "mm_a1", 5) == 0,
          "recvmmsg first message is valid datagram");
    CHECK(mmsg_from[0].sin_addr.s_addr == addr_a.sin_addr.s_addr &&
          mmsg_from[0].sin_port == addr_a.sin_port,
          "recvmmsg source matches peer_a");
    expect_eagain_recvmsg(mmsg_sock, "after draining recvmmsg datagram");

    /* 7. epoll_wait readiness is filtered and clears after draining. */
    CHECK_RET(connect(ep_sock, (struct sockaddr *)&addr_a, sizeof(addr_a)), 0,
              "connect epoll socket to peer_a");
    epfd = epoll_create1(EPOLL_CLOEXEC);
    CHECK(epfd >= 0, "create epoll instance");
    if (epfd < 0)
        goto cleanup;
    struct epoll_event event = {
        .events = EPOLLIN,
        .data.fd = ep_sock,
    };
    CHECK_RET(epoll_ctl(epfd, EPOLL_CTL_ADD, ep_sock, &event), 0,
              "register connected socket with epoll");

    send_datagram(peer_b, "rogue_ep", 8, &addr_ep,
                  "send rogue datagram to epoll socket");
    struct epoll_event out;
    memset(&out, 0, sizeof(out));
    CHECK_RET(epoll_wait(epfd, &out, 1, 500), 0,
              "rogue datagram does not trigger epoll_wait EPOLLIN");

    send_datagram(peer_a, "ep_ok", 5, &addr_ep,
                  "send valid datagram to epoll socket");
    memset(&out, 0, sizeof(out));
    CHECK_RET(epoll_wait(epfd, &out, 1, 500), 1,
              "valid datagram triggers epoll_wait");
    CHECK((out.events & EPOLLIN) != 0 && out.data.fd == ep_sock,
          "epoll_wait reports EPOLLIN for connected socket");

    memset(buf, 0, sizeof(buf));
    memset(&from, 0, sizeof(from));
    from_len = sizeof(from);
    CHECK_RET(recvfrom(ep_sock, buf, sizeof(buf), MSG_DONTWAIT,
                       (struct sockaddr *)&from, &from_len),
              5, "drain valid epoll datagram");
    CHECK(memcmp(buf, "ep_ok", 5) == 0, "drained epoll payload is ep_ok");
    CHECK(from.sin_addr.s_addr == addr_a.sin_addr.s_addr &&
          from.sin_port == addr_a.sin_port,
          "drained epoll source is peer_a");

    memset(&out, 0, sizeof(out));
    CHECK_RET(epoll_wait(epfd, &out, 1, 500), 0,
              "drained socket has no stale epoll readiness");
    expect_eagain_recvfrom(ep_sock, "after draining epoll datagram");

cleanup:
    if (epfd >= 0)
        close(epfd);
    if (ep_sock >= 0)
        close(ep_sock);
    if (mmsg_sock >= 0)
        close(mmsg_sock);
    if (msg_sock >= 0)
        close(msg_sock);
    if (unconn >= 0)
        close(unconn);
    if (peer_b >= 0)
        close(peer_b);
    if (peer_a >= 0)
        close(peer_a);
    if (srv >= 0)
        close(srv);
}

int main(void)
{
    TEST_START("udp-connected-peer-filter");
    run_connected_peer_filter_test();
    TEST_DONE();
}
