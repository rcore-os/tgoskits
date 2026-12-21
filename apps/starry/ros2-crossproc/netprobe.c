/* netprobe.c -- minimal UDP loopback probe for StarryOS.
 *
 * DDS discovery between two processes on one host needs working UDP unicast to
 * the loopback address. StarryOS reports an `lo` device in /proc/net/dev, but
 * that only proves the interface is registered -- not that packets sent to it
 * are ever delivered back. This probe answers three separate questions:
 *
 *   1. does getaddrinfo("localhost") resolve, and to what?
 *   2. can a socket bound to 127.0.0.1 send a datagram to 127.0.0.1 and receive it?
 *   3. can a socket bound to the wildcard address do the same (that is what a
 *      DDS stack usually does, then the destination address decides the path)?
 *
 * A fourth check (eth0 self-addressing) is included for completeness: under
 * QEMU user networking the guest address is fixed at 10.0.2.15 and slirp does
 * not loop the guest's own packets back, so a NO_REPLY there is expected and is
 * itself the evidence that loopback is the only viable path.
 *
 * Build: zig cc -target riscv64-linux-musl -O2 -static -o netprobe netprobe.c
 */
#include <arpa/inet.h>
#include <errno.h>
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static const char *PAYLOAD = "PING";
#define PAYLOAD_LEN 4

static void probe_resolve(const char *name)
{
    struct addrinfo hints;
    struct addrinfo *res = NULL;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_DGRAM;

    int rc = getaddrinfo(name, "7400", &hints, &res);
    if (rc != 0) {
        printf("PROBE resolve %s FAILED rc=%d (%s)\n", name, rc, gai_strerror(rc));
        return;
    }
    int i = 0;
    for (struct addrinfo *r = res; r != NULL; r = r->ai_next, ++i) {
        char host[80];
        if (r->ai_family == AF_INET) {
            const struct sockaddr_in *sa = (const struct sockaddr_in *)r->ai_addr;
            inet_ntop(AF_INET, &sa->sin_addr, host, sizeof(host));
            printf("PROBE resolve %s #%d AF_INET %s\n", name, i, host);
        } else if (r->ai_family == AF_INET6) {
            const struct sockaddr_in6 *sa = (const struct sockaddr_in6 *)r->ai_addr;
            inet_ntop(AF_INET6, &sa->sin6_addr, host, sizeof(host));
            printf("PROBE resolve %s #%d AF_INET6 %s\n", name, i, host);
        } else {
            printf("PROBE resolve %s #%d family=%d\n", name, i, r->ai_family);
        }
    }
    if (i == 0) {
        printf("PROBE resolve %s EMPTY\n", name);
    }
    freeaddrinfo(res);
}

static int udp_echo(const char *label, const char *bind_addr, const char *dest_addr)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        printf("PROBE %s socket_fail errno=%d\n", label, errno);
        return -1;
    }

    struct sockaddr_in local;
    memset(&local, 0, sizeof(local));
    local.sin_family = AF_INET;
    local.sin_port = 0;
    local.sin_addr.s_addr = (bind_addr == NULL) ? INADDR_ANY : inet_addr(bind_addr);

    if (bind(fd, (const struct sockaddr *)&local, sizeof(local)) < 0) {
        printf("PROBE %s bind_fail errno=%d (%s)\n", label, errno, strerror(errno));
        close(fd);
        return -1;
    }

    socklen_t len = sizeof(local);
    if (getsockname(fd, (struct sockaddr *)&local, &len) < 0) {
        printf("PROBE %s getsockname_fail errno=%d\n", label, errno);
        close(fd);
        return -1;
    }
    unsigned short port = ntohs(local.sin_port);

    struct sockaddr_in dest;
    memset(&dest, 0, sizeof(dest));
    dest.sin_family = AF_INET;
    dest.sin_port = htons(port);
    dest.sin_addr.s_addr = inet_addr(dest_addr);

    if (sendto(fd, PAYLOAD, PAYLOAD_LEN, 0, (const struct sockaddr *)&dest, sizeof(dest)) < 0) {
        printf("PROBE %s send_fail errno=%d (%s)\n", label, errno, strerror(errno));
        close(fd);
        return -1;
    }

    struct pollfd pfd;
    pfd.fd = fd;
    pfd.events = POLLIN;
    pfd.revents = 0;
    int pr = poll(&pfd, 1, 2000);
    if (pr <= 0) {
        printf("PROBE %s NO_REPLY poll=%d errno=%d\n", label, pr, errno);
        close(fd);
        return -2;
    }

    char buf[32];
    struct sockaddr_in from;
    socklen_t from_len = sizeof(from);
    ssize_t n = recvfrom(fd, buf, sizeof(buf), 0, (struct sockaddr *)&from, &from_len);
    if (n <= 0) {
        printf("PROBE %s recv_fail errno=%d\n", label, errno);
        close(fd);
        return -3;
    }

    char from_ip[80];
    inet_ntop(AF_INET, &from.sin_addr, from_ip, sizeof(from_ip));
    printf("PROBE %s ECHO_OK from=%s port=%u bytes=%ld\n", label, from_ip,
           (unsigned)ntohs(from.sin_port), (long)n);
    close(fd);
    return 0;
}

int main(int argc, char **argv)
{
    const char *eth_addr = (argc > 1) ? argv[1] : "10.0.2.15";

    probe_resolve("localhost");

    int lo_bound = udp_echo("lo_bind_lo", "127.0.0.1", "127.0.0.1");
    int lo_any = udp_echo("any_bind_lo", NULL, "127.0.0.1");
    printf("PROBE lo_bind_lo=%s any_bind_lo=%s\n",
           lo_bound == 0 ? "OK" : "FAIL", lo_any == 0 ? "OK" : "FAIL");

    char label[64];
    snprintf(label, sizeof(label), "eth_self");
    udp_echo(label, NULL, eth_addr);

    printf("PROBE_DONE\n");
    return 0;
}
