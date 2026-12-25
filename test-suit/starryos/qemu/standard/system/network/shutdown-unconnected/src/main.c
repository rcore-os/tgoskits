#define _GNU_SOURCE

#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static int failures;

static int close_checked(int fd, const char *label)
{
    if (close(fd) == 0) {
        return 0;
    }
    printf("FAIL %s: close errno=%d (%s)\n", label, errno, strerror(errno));
    failures++;
    return 1;
}

static void check_unconnected_shutdown(int family, int type, const char *label)
{
    int fd = socket(family, type, 0);
    if (fd < 0) {
        printf("FAIL %s: socket errno=%d (%s)\n", label, errno, strerror(errno));
        failures++;
        return;
    }

    errno = 0;
    int ret = shutdown(fd, SHUT_RDWR);
    int err = errno;
    if (ret != -1 || err != ENOTCONN) {
        printf("FAIL %s: shutdown returned %d errno=%d (%s), expected -1/ENOTCONN\n",
               label, ret, err, strerror(err));
        failures++;
    } else {
        printf("PASS %s: unconnected shutdown failed with ENOTCONN\n", label);
    }
    close_checked(fd, label);
}

static void check_socketpair_shutdown(int type, const char *label)
{
    int pair[2];
    if (socketpair(AF_UNIX, type, 0, pair) != 0) {
        printf("FAIL %s: socketpair errno=%d (%s)\n", label, errno, strerror(errno));
        failures++;
        return;
    }

    int failed = 0;
    for (int i = 0; i < 2; i++) {
        errno = 0;
        int ret = shutdown(pair[i], SHUT_RDWR);
        if (ret != 0) {
            printf("FAIL %s[%d]: shutdown returned %d errno=%d (%s)\n",
                   label, i, ret, errno, strerror(errno));
            failures++;
            failed = 1;
        }
    }
    if (!failed) {
        printf("PASS %s: connected socketpair shutdown succeeded\n", label);
    }
    close_checked(pair[0], label);
    close_checked(pair[1], label);
}

static void check_listening_tcp_shutdown(void)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        printf("FAIL listening TCP: socket errno=%d (%s)\n", errno, strerror(errno));
        failures++;
        return;
    }

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port = 0;

    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0 ||
        listen(fd, 1) != 0) {
        printf("FAIL listening TCP: bind/listen errno=%d (%s)\n", errno, strerror(errno));
        failures++;
        close_checked(fd, "listening TCP");
        return;
    }

    errno = 0;
    int ret = shutdown(fd, SHUT_RDWR);
    if (ret != 0) {
        printf("FAIL listening TCP: shutdown returned %d errno=%d (%s)\n",
               ret, errno, strerror(errno));
        failures++;
    } else {
        printf("PASS listening TCP: shutdown succeeded\n");
    }
    close_checked(fd, "listening TCP");
}

static void check_connected_udp_shutdown(void)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        printf("FAIL connected UDP: socket errno=%d (%s)\n", errno, strerror(errno));
        failures++;
        return;
    }

    struct sockaddr_in remote;
    memset(&remote, 0, sizeof(remote));
    remote.sin_family = AF_INET;
    remote.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    remote.sin_port = htons(9999);

    if (connect(fd, (struct sockaddr *)&remote, sizeof(remote)) != 0) {
        printf("FAIL connected UDP: connect errno=%d (%s)\n", errno, strerror(errno));
        failures++;
        close_checked(fd, "connected UDP");
        return;
    }

    errno = 0;
    int ret = shutdown(fd, SHUT_RDWR);
    if (ret != 0) {
        printf("FAIL connected UDP: shutdown returned %d errno=%d (%s)\n",
               ret, errno, strerror(errno));
        failures++;
    } else {
        printf("PASS connected UDP: shutdown succeeded\n");
    }
    close_checked(fd, "connected UDP");
}

static void check_connected_tcp_shutdown(void)
{
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    if (listener < 0) {
        printf("FAIL connected TCP: listener socket errno=%d (%s)\n",
               errno, strerror(errno));
        failures++;
        return;
    }

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port = 0;

    if (bind(listener, (struct sockaddr *)&addr, sizeof(addr)) != 0 ||
        listen(listener, 1) != 0) {
        printf("FAIL connected TCP: bind/listen errno=%d (%s)\n",
               errno, strerror(errno));
        failures++;
        close_checked(listener, "connected TCP listener");
        return;
    }

    socklen_t addr_len = sizeof(addr);
    if (getsockname(listener, (struct sockaddr *)&addr, &addr_len) != 0) {
        printf("FAIL connected TCP: getsockname errno=%d (%s)\n",
               errno, strerror(errno));
        failures++;
        close_checked(listener, "connected TCP listener");
        return;
    }

    int client = socket(AF_INET, SOCK_STREAM, 0);
    if (client < 0) {
        printf("FAIL connected TCP: client socket errno=%d (%s)\n",
               errno, strerror(errno));
        failures++;
        close_checked(listener, "connected TCP listener");
        return;
    }

    if (connect(client, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        printf("FAIL connected TCP: connect errno=%d (%s)\n", errno, strerror(errno));
        failures++;
        close_checked(client, "connected TCP client");
        close_checked(listener, "connected TCP listener");
        return;
    }

    int server = accept(listener, NULL, NULL);
    if (server < 0) {
        printf("FAIL connected TCP: accept errno=%d (%s)\n", errno, strerror(errno));
        failures++;
        close_checked(client, "connected TCP client");
        close_checked(listener, "connected TCP listener");
        return;
    }

    int ret = shutdown(client, SHUT_RDWR);
    if (ret != 0) {
        printf("FAIL connected TCP client: shutdown returned %d errno=%d (%s)\n",
               ret, errno, strerror(errno));
        failures++;
    } else {
        printf("PASS connected TCP client: shutdown succeeded\n");
    }

    ret = shutdown(server, SHUT_RDWR);
    if (ret != 0) {
        printf("FAIL connected TCP server: shutdown returned %d errno=%d (%s)\n",
               ret, errno, strerror(errno));
        failures++;
    } else {
        printf("PASS connected TCP server: shutdown succeeded\n");
    }

    close_checked(client, "connected TCP client");
    close_checked(server, "connected TCP server");
    close_checked(listener, "connected TCP listener");
}

int main(void)
{
    check_unconnected_shutdown(AF_INET, SOCK_STREAM, "inet stream");
    check_unconnected_shutdown(AF_INET, SOCK_DGRAM, "inet dgram");
    check_unconnected_shutdown(AF_UNIX, SOCK_STREAM, "unix stream");
    check_unconnected_shutdown(AF_UNIX, SOCK_DGRAM, "unix dgram");
    check_socketpair_shutdown(SOCK_STREAM, "unix stream socketpair");
    check_socketpair_shutdown(SOCK_DGRAM, "unix dgram socketpair");
    check_listening_tcp_shutdown();
    check_connected_udp_shutdown();
    check_connected_tcp_shutdown();

    if (failures != 0) {
        printf("SHUTDOWN_UNCONNECTED_FAILED: %d failure(s)\n", failures);
        return 1;
    }
    puts("SHUTDOWN_UNCONNECTED_PASSED");
    return 0;
}
