#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

union control_buffer {
    struct cmsghdr align;
    char bytes[CMSG_SPACE(sizeof(struct ucred))];
};

static ssize_t send_credentials(int socket, struct ucred credentials)
{
    union control_buffer control = {0};
    struct iovec data = {.iov_base = "x", .iov_len = 1};
    struct msghdr msg = {
        .msg_iov = &data, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes),
    };
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    header->cmsg_level = SOL_SOCKET;
    header->cmsg_type = SCM_CREDENTIALS;
    header->cmsg_len = CMSG_LEN(sizeof(credentials));
    memcpy(CMSG_DATA(header), &credentials, sizeof(credentials));
    return sendmsg(socket, &msg, 0);
}

static int receive_credentials(int socket, const struct ucred *expected)
{
    char byte = 0;
    struct iovec data = {.iov_base = &byte, .iov_len = 1};
    union control_buffer control = {0};
    struct msghdr msg = {
        .msg_iov = &data, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes),
    };
    if (recvmsg(socket, &msg, 0) != 1 || byte != 'x' || (msg.msg_flags & MSG_CTRUNC))
        return 1;
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    if (expected == NULL)
        return header != NULL;
    if (header == NULL || header->cmsg_level != SOL_SOCKET ||
        header->cmsg_type != SCM_CREDENTIALS || header->cmsg_len != CMSG_LEN(sizeof(*expected)))
        return 1;
    struct ucred received;
    memcpy(&received, CMSG_DATA(header), sizeof(received));
    return received.pid != expected->pid || received.uid != expected->uid ||
           received.gid != expected->gid || CMSG_NXTHDR(&msg, header) != NULL;
}

static int test_socket(int type)
{
    int pair[2];
    if (socketpair(AF_UNIX, type, 0, pair) < 0)
        return 1;

    struct ucred actual = {.pid = getpid(), .uid = getuid(), .gid = getgid()};
    int enabled = 1;
    int disabled = 0;
    int result = 1;
    if (send_credentials(pair[0], actual) == 1 &&
        setsockopt(pair[1], SOL_SOCKET, SO_PASSCRED, &enabled, sizeof(enabled)) == 0 &&
        receive_credentials(pair[1], &actual) == 0 &&
        send_credentials(pair[0], actual) == 1 &&
        setsockopt(pair[1], SOL_SOCKET, SO_PASSCRED, &disabled, sizeof(disabled)) == 0 &&
        receive_credentials(pair[1], NULL) == 0)
        result = 0;
    close(pair[0]);
    close(pair[1]);
    return result;
}

static int test_forged_uid(void)
{
    pid_t child = fork();
    if (child < 0)
        return 1;
    if (child == 0) {
        if (geteuid() == 0 && (setgid(65534) < 0 || setuid(65534) < 0))
            _exit(2);
        int pair[2];
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) < 0)
            _exit(2);
        struct ucred forged = {.pid = getpid(), .uid = 0, .gid = getgid()};
        _exit(send_credentials(pair[0], forged) == -1 && errno == EPERM ? 0 : 1);
    }
    int status;
    return waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

int main(void)
{
    if (test_socket(SOCK_STREAM) || test_socket(SOCK_DGRAM) || test_forged_uid()) {
        fputs("UNIX_SCM_CREDENTIALS_FAIL\n", stderr);
        return 1;
    }
    puts("UNIX_SCM_CREDENTIALS_PASS");
    return 0;
}
