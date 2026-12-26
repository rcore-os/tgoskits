#define _GNU_SOURCE

#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

/*
 * Exercise real TCP construction, allocation failure, and resource release.
 * The ordinary system-suite VM has a bounded heap. Its large TCP buffers
 * exhaust memory before this descriptor ceiling. No peer or packet traffic
 * is needed, and all acquired descriptors are closed before reporting.
 *
 * --descriptor-limit provides a small Linux control for the same construction
 * and recovery lifecycle, where the native stack allocates buffers lazily.
 * It does not claim to reproduce Starry's eager-buffer memory pressure.
 */
enum { MAX_SOCKETS = 65536 };
static volatile int descriptors[MAX_SOCKETS];

int main(int argc, char **argv)
{
    const int descriptor_control = argc == 2 &&
        strcmp(argv[1], "--descriptor-limit") == 0;
    if (argc > 1 && !descriptor_control) {
        fprintf(stderr, "unexpected socket-creation arguments\n");
        return 1;
    }

    setvbuf(stdout, NULL, _IONBF, 0);
    printf("SOCKET_CREATION_BEGIN: mode=%s\n",
           descriptor_control ? "descriptor-control" : "buffer-pressure");

    struct rlimit limit;
    if (getrlimit(RLIMIT_NOFILE, &limit) != 0) {
        perror("getrlimit");
        return 1;
    }
    limit.rlim_cur = descriptor_control ? 64 : MAX_SOCKETS;
    if (limit.rlim_max < limit.rlim_cur)
        limit.rlim_max = limit.rlim_cur;
    if (setrlimit(RLIMIT_NOFILE, &limit) != 0) {
        perror("setrlimit");
        return 1;
    }

    /* Materialize the descriptor array before applying memory pressure. */
    for (int i = 0; i < MAX_SOCKETS; ++i)
        descriptors[i] = -1;

    int count = 0;
    int failure = 0;
    while (count < MAX_SOCKETS) {
        int fd = (int)syscall(SYS_socket, AF_INET,
                             SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (fd < 0) {
            failure = errno;
            break;
        }
        descriptors[count++] = fd;
    }

    int close_errors = 0;
    const int first_fd = count ? descriptors[0] : -1;
    for (int i = count; i > 0; --i)
        if (syscall(SYS_close, descriptors[i - 1]) != 0)
            ++close_errors;

    const int expected = descriptor_control ? EMFILE : ENOMEM;
    printf("SOCKET_CREATION_RELEASED: count=%d errno=%d expected=%d close_errors=%d\n",
           count, failure, expected, close_errors);
    if (count == 0 || failure != expected || close_errors != 0)
        return 1;

    int recovered = (int)syscall(SYS_socket, AF_INET,
                                 SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (recovered < 0) {
        perror("socket after release");
        return 1;
    }
    const int reused_first_slot = recovered == first_fd;
    const int recovered_close = (int)syscall(SYS_close, recovered);
    if (!reused_first_slot || recovered_close != 0) {
        fprintf(stderr, "socket recovery did not restore descriptor ownership\n");
        return 1;
    }
    puts("STARRY_GROUPED_TEST_PASSED: socket-creation");
    return 0;
}
