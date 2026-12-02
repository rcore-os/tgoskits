#define _GNU_SOURCE
#include "test_framework.h"
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

static socklen_t ip_address_size(int family)
{
    return family == AF_INET ? sizeof(struct sockaddr_in) : sizeof(struct sockaddr_in6);
}

static unsigned short ip_address_port(const struct sockaddr_storage *address)
{
    if (address->ss_family == AF_INET)
        return ((const struct sockaddr_in *)address)->sin_port;
    return ((const struct sockaddr_in6 *)address)->sin6_port;
}

static void check_unbound_name(int fd, int family)
{
    struct sockaddr_storage expected = {0};
    expected.ss_family = family;
    socklen_t size = ip_address_size(family);
    struct sockaddr_storage got;
    memset(&got, 0xa5, sizeof(got));
    socklen_t length = sizeof(got);
    CHECK_RET(syscall(SYS_getsockname, fd, &got, &length), 0,
              "unbound IP socket has a local name without binding");
    CHECK(length == size && memcmp(&got, &expected, size) == 0,
          "unbound name is the domain's wildcard address and port zero");

    memset(&got, 0xa5, sizeof(got));
    length = sizeof(got);
    CHECK_RET(syscall(SYS_getsockname, fd, &got, &length), 0,
              "repeated local-name query succeeds");
    CHECK(length == size && memcmp(&got, &expected, size) == 0,
          "repeated query does not allocate a local port");

    unsigned char buffer[sizeof(struct sockaddr_storage)];
    unsigned char sentinel[sizeof(buffer)];
    memset(buffer, 0xa5, sizeof(buffer));
    memcpy(sentinel, buffer, sizeof(buffer));
    length = 0;
    CHECK_RET(syscall(SYS_getsockname, fd, buffer, &length), 0,
              "unbound query accepts zero output capacity");
    CHECK(length == size && memcmp(buffer, sentinel, sizeof(buffer)) == 0,
          "zero capacity reports the full length without writing bytes");

    length = 1;
    CHECK_RET(syscall(SYS_getsockname, fd, buffer, &length), 0,
              "unbound query accepts a short output buffer");
    CHECK(length == size && buffer[0] == ((unsigned char *)&expected)[0] &&
              memcmp(buffer + 1, sentinel + 1, sizeof(buffer) - 1) == 0,
          "short query writes only its capacity and reports the full length");

    length = sizeof(got);
    CHECK_ERR(syscall(SYS_getpeername, fd, &got, &length), ENOTCONN,
              "local-name queries do not connect the socket");
}

static void check_udp_name_lifecycle(int family)
{
    printf("  UDP local-name lifecycle: family=%d\n", family);
    int receiver = socket(family, SOCK_DGRAM, 0);
    CHECK(receiver >= 0, "create UDP socket for local-name lifecycle");
    if (receiver < 0)
        return;
    check_unbound_name(receiver, family);

    struct sockaddr_storage target = {0};
    target.ss_family = family;
    socklen_t size = ip_address_size(family);
    if (family == AF_INET) {
        ((struct sockaddr_in *)&target)->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    } else {
        /* Use the supported IPv4-mapped path; native ::1 is tracked separately. */
        CHECK_RET(inet_pton(AF_INET6, "::ffff:127.0.0.1",
                           &((struct sockaddr_in6 *)&target)->sin6_addr), 1,
                  "prepare IPv4-mapped loopback destination");
    }
    int bind_result = bind(receiver, (struct sockaddr *)&target, size);
    CHECK_RET(bind_result, 0,
              "local-name queries leave the socket available for explicit bind");
    if (bind_result != 0) {
        close(receiver);
        return;
    }
    struct sockaddr_storage bound = {0};
    socklen_t length = sizeof(bound);
    CHECK_RET(syscall(SYS_getsockname, receiver, &bound, &length), 0,
              "explicitly bound UDP socket reports its local name");
    unsigned short receiver_port = ip_address_port(&bound);
    if (family == AF_INET)
        ((struct sockaddr_in *)&target)->sin_port = receiver_port;
    else
        ((struct sockaddr_in6 *)&target)->sin6_port = receiver_port;
    CHECK(length == size && receiver_port != 0 && memcmp(&target, &bound, size) == 0,
          "explicit bind preserves the exact address identity and assigned port");

    int sender = socket(family, SOCK_DGRAM, 0);
    CHECK(sender >= 0, "create unbound UDP sender");
    if (sender < 0) {
        close(receiver);
        return;
    }
    check_unbound_name(sender, family);
    const char byte = 'N';
    CHECK_RET(sendto(sender, &byte, 1, 0, (struct sockaddr *)&target, size), 1,
              "first sendto still implicitly binds an unbound UDP socket");
    struct sockaddr_storage sent_name = {0};
    length = sizeof(sent_name);
    CHECK_RET(syscall(SYS_getsockname, sender, &sent_name, &length), 0,
              "local-name query succeeds after first sendto");
    unsigned short sender_port = ip_address_port(&sent_name);
    CHECK(length == size && sent_name.ss_family == family && sender_port != 0,
          "first sendto assigns a nonzero port in the socket's domain");
    struct sockaddr_storage repeated = {0};
    length = sizeof(repeated);
    CHECK_RET(syscall(SYS_getsockname, sender, &repeated, &length), 0,
              "query after sendto remains stable");
    CHECK(length == size && memcmp(&sent_name, &repeated, size) == 0,
          "assigned endpoint is stable across queries");
    length = sizeof(repeated);
    CHECK_ERR(syscall(SYS_getpeername, sender, &repeated, &length), ENOTCONN,
              "sendto and local-name queries do not establish a default peer");

    struct pollfd pollfd = {.fd = receiver, .events = POLLIN};
    int ready = poll(&pollfd, 1, 2000);
    CHECK(ready == 1 && (pollfd.revents & POLLIN),
          "the first datagram reaches the explicitly bound receiver");
    if (ready == 1 && (pollfd.revents & POLLIN)) {
        char received = 0;
        struct sockaddr_storage source = {0};
        length = sizeof(source);
        CHECK_RET(recvfrom(receiver, &received, 1, 0, (struct sockaddr *)&source, &length),
                  1, "receive the first implicitly bound datagram");
        CHECK(received == byte && length == size && source.ss_family == family &&
                  ip_address_port(&source) == sender_port,
              "received source port matches the sender's queried port");
    }
    close(sender);
    close(receiver);
}

int main(void)
{
    TEST_START("getsockname");

    check_udp_name_lifecycle(AF_INET);
    check_udp_name_lifecycle(AF_INET6);
    int tcp6 = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(tcp6 >= 0, "create unbound IPv6 TCP socket");
    if (tcp6 >= 0) {
        check_unbound_name(tcp6, AF_INET6);
        close(tcp6);
    }

    /* ================================================================
     * 1. TCP 绑定后 getsockname — 验证返回地址与绑定地址一致
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(fd >= 0, "socket(AF_INET, SOCK_STREAM) creates TCP socket");

        struct sockaddr_in bind_addr = {
            .sin_family = AF_INET,
            .sin_port = 0,
            .sin_addr = { .s_addr = htonl(INADDR_LOOPBACK) },
        };
        CHECK_RET(bind(fd, (struct sockaddr *)&bind_addr, sizeof(bind_addr)),
                  0, "bind to 127.0.0.1:0");

        struct sockaddr_in got = {0};
        socklen_t got_len = sizeof(got);
        CHECK_RET(getsockname(fd, (struct sockaddr *)&got, &got_len), 0,
                  "getsockname on bound TCP socket returns 0");
        CHECK(got.sin_family == AF_INET,
              "getsockname reports AF_INET");
        CHECK(got.sin_port != 0,
              "getsockname reports non-zero port");
        CHECK(got.sin_addr.s_addr == htonl(INADDR_LOOPBACK),
              "getsockname reports loopback address");
        CHECK(got_len == sizeof(struct sockaddr_in),
              "getsockname addrlen equals sizeof(sockaddr_in)");

        close(fd);
    }

    /* ================================================================
     * 2. UDP 绑定后 getsockname — 验证地址族和端口
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_DGRAM, 0);
        CHECK(fd >= 0, "socket(AF_INET, SOCK_DGRAM) creates UDP socket");

        struct sockaddr_in bind_addr = {
            .sin_family = AF_INET,
            .sin_port = 0,
            .sin_addr = { .s_addr = htonl(INADDR_ANY) },
        };
        CHECK_RET(bind(fd, (struct sockaddr *)&bind_addr, sizeof(bind_addr)),
                  0, "bind UDP to INADDR_ANY:0");

        struct sockaddr_in got = {0};
        socklen_t got_len = sizeof(got);
        CHECK_RET(getsockname(fd, (struct sockaddr *)&got, &got_len), 0,
                  "getsockname on bound UDP socket returns 0");
        CHECK(got.sin_family == AF_INET,
              "UDP getsockname reports AF_INET");
        CHECK(got.sin_port != 0,
              "UDP getsockname reports non-zero port");

        close(fd);
    }

    /* ================================================================
     * 3. 未绑定 socket — getsockname 应成功，端口为 0
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(fd >= 0, "create unbound TCP socket");

        struct sockaddr_in got = {0};
        socklen_t got_len = sizeof(got);
        CHECK_RET(getsockname(fd, (struct sockaddr *)&got, &got_len), 0,
                  "getsockname on unbound socket returns success");
        CHECK(got.sin_family == AF_INET,
              "unbound getsockname reports AF_INET");
        CHECK(got.sin_port == 0,
              "unbound getsockname reports port=0");

        close(fd);
    }

    /* ================================================================
     * 4. 无效 fd (-1) — 应返回 EBADF
     * ================================================================ */
    {
        struct sockaddr_in got = {0};
        socklen_t got_len = sizeof(got);
        CHECK_ERR(getsockname(-1, (struct sockaddr *)&got, &got_len),
                  EBADF, "getsockname(fd=-1) returns EBADF");
    }

    /* ================================================================
     * 5. 已关闭的 fd — 应返回 EBADF
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(fd >= 0, "create socket for close test");
        close(fd);

        struct sockaddr_in got = {0};
        socklen_t got_len = sizeof(got);
        CHECK_ERR(getsockname(fd, (struct sockaddr *)&got, &got_len),
                  EBADF, "getsockname on closed fd returns EBADF");
    }

    /* ================================================================
     * 6. 非 socket fd — 应返回 ENOTSOCK
     * ================================================================ */
    {
        int fd = open("/dev/null", O_RDONLY);
        CHECK(fd >= 0, "open /dev/null for non-socket test");

        struct sockaddr_in got = {0};
        socklen_t got_len = sizeof(got);
        CHECK_ERR(getsockname(fd, (struct sockaddr *)&got, &got_len),
                  ENOTSOCK, "getsockname on non-socket fd returns ENOTSOCK");

        close(fd);
    }

    /* ================================================================
     * 7. addrlen=0 — getsockname 应成功并将 addrlen 更新为实际大小
     *    Linux 行为: 返回 0，addrlen 被设为实际地址长度
     * ================================================================ */
    {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(fd >= 0, "create socket for addrlen=0 test");

        struct sockaddr_in bind_addr = {
            .sin_family = AF_INET,
            .sin_port = 0,
            .sin_addr = { .s_addr = htonl(INADDR_LOOPBACK) },
        };
        CHECK_RET(bind(fd, (struct sockaddr *)&bind_addr, sizeof(bind_addr)),
                  0, "bind for addrlen=0 test");

        char buf[256] = {0};
        socklen_t len = 0;
        int ret = getsockname(fd, (struct sockaddr *)buf, &len);
        CHECK(ret == 0, "getsockname with addrlen=0 returns 0");
        CHECK(len > 0, "getsockname with addrlen=0 updates addrlen > 0");
        CHECK(len == sizeof(struct sockaddr_in),
              "getsockname with addrlen=0 reports sizeof(sockaddr_in)");

        close(fd);
    }

    TEST_DONE();
}
