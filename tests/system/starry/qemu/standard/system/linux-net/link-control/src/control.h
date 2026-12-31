#pragma once
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <linux/capability.h>
#include <linux/if_ether.h>
#include <linux/if_packet.h>
#include <linux/if_tun.h>
#include <linux/rtnetlink.h>
#include <poll.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { \
    fprintf(stderr, "link-control FAIL at %s:%d: %s (%s)\n", __FILE__, __LINE__, #x, strerror(errno)); \
    exit(1); \
} } while (0)

#include <sys/mman.h>
#include <sys/wait.h>
#include <linux/genetlink.h>
#include <signal.h>

static inline void readable(int fd)
{
    struct pollfd p = {.fd = fd, .events = POLLIN};
    CHECK(poll(&p, 1, 3000) == 1 && (p.revents & POLLIN));
}

void check_protocols(void);
void check_routes(int fd, int tap, int index, const uint8_t *gateway);
void check_message_faults(int fd, int packet);
void check_ping(int control);
