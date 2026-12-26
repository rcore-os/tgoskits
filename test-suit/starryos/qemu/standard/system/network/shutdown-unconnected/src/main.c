#define _GNU_SOURCE
#include "test_framework.h"

#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

/*
 * Linux rejects shutdown() with ENOTCONN for an INET socket that is neither
 * connected nor listening, regardless of the requested direction, and keeps
 * accepting it on connected TCP/UDP sockets, including repeated calls while
 * the connection drains. AF_UNIX sockets accept shutdown() even before
 * connect(). LTP shutdown02 checks the bound but unconnected TCP case, which
 * Starry used to report as success; this case pins the INET error and keeps
 * connected and AF_UNIX behavior unchanged.
 */

static int bind_loopback_tcp(int *port)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        return -1;
    }
    struct sockaddr_in addr = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
        .sin_port = 0,
    };
    if (bind(fd, (struct sockaddr *)&addr, sizeof addr) != 0) {
        close(fd);
        return -1;
    }
    socklen_t len = sizeof addr;
    if (getsockname(fd, (struct sockaddr *)&addr, &len) != 0) {
        close(fd);
        return -1;
    }
    *port = ntohs(addr.sin_port);
    return fd;
}

static int bind_loopback_udp(int *port)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        return -1;
    }
    struct sockaddr_in addr = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
        .sin_port = 0,
    };
    if (bind(fd, (struct sockaddr *)&addr, sizeof addr) != 0) {
        close(fd);
        return -1;
    }
    socklen_t len = sizeof addr;
    if (getsockname(fd, (struct sockaddr *)&addr, &len) != 0) {
        close(fd);
        return -1;
    }
    *port = ntohs(addr.sin_port);
    return fd;
}

static void expect_shutdown_enotconn(const char *what, int fd)
{
    static const int hows[] = { SHUT_RD, SHUT_WR, SHUT_RDWR };
    for (size_t i = 0; i < sizeof hows / sizeof hows[0]; i++) {
        char msg[160];
        snprintf(msg, sizeof msg, "%s rejects shutdown(how=%d) with ENOTCONN",
                 what, hows[i]);
        errno = 0;
        int ret = shutdown(fd, hows[i]);
        CHECK(ret == -1 && errno == ENOTCONN, msg);
    }
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    TEST_START("shutdown on unconnected INET sockets reports ENOTCONN");

    /* TCP before bind and after bind: both are still unconnected. */
    int tcp_unbound = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(tcp_unbound >= 0, "create unbound TCP socket");
    expect_shutdown_enotconn("unbound TCP socket", tcp_unbound);

    /* Linux checks the direction before the connection state. */
    CHECK_ERR(shutdown(tcp_unbound, 3), EINVAL, "TCP socket rejects invalid how=3 with EINVAL");
    CHECK_ERR(shutdown(tcp_unbound, -1), EINVAL, "TCP socket rejects invalid how=-1 with EINVAL");
    CHECK_RET(close(tcp_unbound), 0, "close unbound TCP socket");

    int tcp_port = 0;
    int tcp_bound = bind_loopback_tcp(&tcp_port);
    CHECK(tcp_bound >= 0, "create bound-only TCP socket");
    expect_shutdown_enotconn("bound-only TCP socket", tcp_bound);
    CHECK_RET(close(tcp_bound), 0, "close bound-only TCP socket");

    int udp_unbound = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(udp_unbound >= 0, "create unbound UDP socket");
    expect_shutdown_enotconn("unbound UDP socket", udp_unbound);
    CHECK_ERR(shutdown(udp_unbound, 7), EINVAL, "UDP socket rejects invalid how=7 with EINVAL");
    CHECK_RET(close(udp_unbound), 0, "close unbound UDP socket");

    int udp_port = 0;
    int udp_bound = bind_loopback_udp(&udp_port);
    CHECK(udp_bound >= 0, "create bound-only UDP socket");
    expect_shutdown_enotconn("bound-only UDP socket", udp_bound);
    CHECK_RET(close(udp_bound), 0, "close bound-only UDP socket");

    /* Connected TCP pair over loopback still accepts shutdown. */
    int server = socket(AF_INET, SOCK_STREAM, 0);
    int listen_port = 0;
    CHECK(server >= 0, "create TCP server socket");
    struct sockaddr_in tcp_addr = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
        .sin_port = 0,
    };
    CHECK_RET(bind(server, (struct sockaddr *)&tcp_addr, sizeof tcp_addr), 0,
              "bind TCP server to loopback");
    socklen_t tcp_len = sizeof tcp_addr;
    CHECK_RET(getsockname(server, (struct sockaddr *)&tcp_addr, &tcp_len), 0,
              "read bound TCP server address");
    listen_port = ntohs(tcp_addr.sin_port);
    CHECK(listen_port != 0, "bound TCP server has a non-zero port");
    CHECK_RET(listen(server, 1), 0, "listen on bound TCP socket");

    int client = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(client >= 0, "create TCP client socket");
    CHECK_RET(connect(client, (struct sockaddr *)&tcp_addr, sizeof tcp_addr), 0,
              "connect TCP client to loopback server");
    int accepted = accept(server, NULL, NULL);
    CHECK(accepted >= 0, "accept the loopback TCP connection");
    CHECK_RET(shutdown(client, SHUT_WR), 0, "connected TCP socket accepts shutdown(SHUT_WR)");
    CHECK_RET(shutdown(client, SHUT_WR), 0,
              "repeated shutdown(SHUT_WR) on connected TCP still succeeds");
    /* The client stays in FIN-WAIT while the accepted peer keeps its side
     * open, so repeated SHUT_RDWR still succeeds even after the first call
     * marked the socket shut down. */
    CHECK_RET(shutdown(client, SHUT_RDWR), 0,
              "connected TCP socket accepts shutdown(SHUT_RDWR)");
    CHECK_RET(shutdown(client, SHUT_RDWR), 0,
              "repeated shutdown(SHUT_RDWR) on draining TCP still succeeds");
    CHECK_RET(shutdown(accepted, SHUT_RDWR), 0, "accepted TCP socket accepts shutdown(SHUT_RDWR)");
    CHECK_RET(close(client), 0, "close TCP client");
    CHECK_RET(close(accepted), 0, "close accepted TCP socket");
    CHECK_RET(close(server), 0, "close TCP server socket");

    /* Connected UDP socket also accepts shutdown. */
    int udp_receiver = bind_loopback_udp(&udp_port);
    CHECK(udp_receiver >= 0, "create bound UDP receiver");
    int udp_peer = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(udp_peer >= 0, "create UDP peer socket");
    struct sockaddr_in udp_addr = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
        .sin_port = htons(udp_port),
    };
    CHECK_RET(connect(udp_peer, (struct sockaddr *)&udp_addr, sizeof udp_addr), 0,
              "connect UDP peer to the receiver");
    CHECK_RET(shutdown(udp_peer, SHUT_RDWR), 0, "connected UDP socket accepts shutdown(SHUT_RDWR)");
    CHECK_RET(shutdown(udp_peer, SHUT_RDWR), 0,
              "repeated shutdown(SHUT_RDWR) on connected UDP still succeeds");
    CHECK_RET(close(udp_peer), 0, "close UDP peer");
    CHECK_RET(close(udp_receiver), 0, "close UDP receiver");

    /* AF_UNIX sockets accept shutdown even without a connection; the fix must
     * not turn the INET rule into a global rejection. */
    int unix_stream = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(unix_stream >= 0, "create unconnected AF_UNIX stream socket");
    CHECK_RET(shutdown(unix_stream, SHUT_RDWR), 0,
              "unconnected AF_UNIX stream socket accepts shutdown");
    CHECK_RET(close(unix_stream), 0, "close AF_UNIX stream socket");

    int unix_dgram = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(unix_dgram >= 0, "create unconnected AF_UNIX datagram socket");
    CHECK_RET(shutdown(unix_dgram, SHUT_RDWR), 0,
              "unconnected AF_UNIX datagram socket accepts shutdown");
    CHECK_RET(close(unix_dgram), 0, "close AF_UNIX datagram socket");

    TEST_DONE();
    return __fail == 0 ? 0 : 1;
}
