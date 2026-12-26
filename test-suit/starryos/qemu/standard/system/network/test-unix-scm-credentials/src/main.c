#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <sys/syscall.h>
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
    return syscall(SYS_sendmsg, socket, &msg, 0);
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
    if (syscall(SYS_recvmsg, socket, &msg, 0) != 1 || byte != 'x' || (msg.msg_flags & MSG_CTRUNC))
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

static int write_namespace_file(const char *path, const char *text)
{
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    ssize_t count = write(fd, text, strlen(text));
    close(fd);
    return count == (ssize_t)strlen(text) ? 0 : -1;
}

static int map_receiver_ids(const char *uid_map, const char *gid_map)
{
    if (uid_map && write_namespace_file("/proc/self/uid_map", uid_map)) return 1;
    if (gid_map && (write_namespace_file("/proc/self/setgroups", "deny\n") ||
                   write_namespace_file("/proc/self/gid_map", gid_map))) return 1;
    return 0;
}

static int test_namespace_sender(void)
{
    int pair[2], enabled = 1;
    if (socketpair(AF_UNIX, SOCK_DGRAM, 0, pair) ||
        setsockopt(pair[1], SOL_SOCKET, SO_PASSCRED, &enabled, sizeof(enabled))) return 1;
    pid_t child = fork();
    if (child == 0) {
        close(pair[1]);
        int result = syscall(SYS_unshare, CLONE_NEWUSER) != 0;
        struct ucred credentials = {.pid = getpid(), .uid = 65534, .gid = 65534};
        if (send_credentials(pair[0], credentials) != -1 || errno != EINVAL) result = 1;
        if (map_receiver_ids("1000 0 1\n", "2000 0 1\n")) _exit(2);
        credentials.uid = 1000;
        credentials.gid = 2000;
        if (send_credentials(pair[0], credentials) != 1) result = 1;
        close(pair[0]);
        _exit(result);
    }
    close(pair[0]);
    struct pollfd ready = {.fd = pair[1], .events = POLLIN};
    struct ucred expected = {.pid = child, .uid = 0, .gid = 0};
    int result = poll(&ready, 1, 5000) != 1 || receive_credentials(pair[1], &expected);
    close(pair[1]);
    int status = 0;
    result |= child < 0 || waitpid(child, &status, 0) != child ||
              !WIFEXITED(status) || WEXITSTATUS(status) != 0;
    return result;
}

static int test_namespace_receiver(const char *uid_map, const char *gid_map,
                                   unsigned uid, unsigned gid)
{
    int pair[2], enabled = 1;
    if (socketpair(AF_UNIX, SOCK_DGRAM, 0, pair) ||
        setsockopt(pair[1], SOL_SOCKET, SO_PASSCRED, &enabled, sizeof(enabled))) return 1;
    struct ucred credentials = {.pid = getpid(), .uid = getuid(), .gid = getgid()};
    if (send_credentials(pair[0], credentials) != 1) return 1;
    pid_t child = fork();
    if (child == 0) {
        close(pair[0]);
        if (syscall(SYS_unshare, CLONE_NEWUSER) || map_receiver_ids(uid_map, gid_map)) _exit(2);
        credentials.uid = uid;
        credentials.gid = gid;
        _exit(receive_credentials(pair[1], &credentials));
    }
    close(pair[0]);
    close(pair[1]);
    int status = 0;
    return child < 0 || waitpid(child, &status, 0) != child ||
           !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

int main(void)
{
    int failed = test_socket(SOCK_STREAM) | test_socket(SOCK_DGRAM) | test_forged_uid();
    failed |= test_namespace_sender();
    failed |= test_namespace_receiver(NULL, NULL, 65534, 65534);
    failed |= test_namespace_receiver("3000 0 1\n", NULL, 3000, 65534);
    failed |= test_namespace_receiver("3000 0 1\n", "4000 0 1\n", 3000, 4000);
    if (failed) {
        fputs("UNIX_SCM_CREDENTIALS_FAIL\n", stderr);
        return 1;
    }
    puts("UNIX_SCM_CREDENTIALS_PASS");
    return 0;
}
