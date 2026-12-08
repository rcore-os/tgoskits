#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#define REQUIRE(condition) do {                                      \
    if (!(condition)) {                                               \
        fprintf(stderr, "%s:%d: %s (errno=%d)\n",                     \
                __FILE__, __LINE__, #condition, errno);              \
        return EXIT_FAILURE;                                          \
    }                                                                \
} while (0)

static int run_as_non_root(const char *directory)
{
    if (geteuid() == 0) {
        REQUIRE(setgid(1000) == 0);
        REQUIRE(setuid(1000) == 0);
    }
    REQUIRE(geteuid() != 0);
    REQUIRE(chdir(directory) == 0);
    umask(0027);

    const struct sockaddr_un address = {
        .sun_family = AF_UNIX,
        .sun_path = "./endpoint",
    };
    const struct sockaddr *addr = (const struct sockaddr *)&address;
    const socklen_t len = offsetof(struct sockaddr_un, sun_path) + sizeof("./endpoint");
    const int receiver = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    const int sender = socket(AF_UNIX, SOCK_DGRAM, 0);
    REQUIRE(receiver >= 0 && sender >= 0);
    REQUIRE(bind(receiver, addr, len) == 0);

    struct stat st;
    REQUIRE(lstat("endpoint", &st) == 0);
    REQUIRE(S_ISSOCK(st.st_mode) && (st.st_mode & 0777) == 0750);
    REQUIRE(st.st_uid == geteuid() && st.st_gid == getegid());
    REQUIRE(bind(sender, addr, len) == -1 && errno == EADDRINUSE);

    char received;
    REQUIRE(sendto(sender, "a", 1, 0, addr, len) == 1);
    REQUIRE(recv(receiver, &received, sizeof(received), 0) == 1 && received == 'a');
    REQUIRE(connect(sender, addr, len) == 0);
    REQUIRE(send(sender, "b", 1, 0) == 1);
    REQUIRE(recv(receiver, &received, sizeof(received), 0) == 1 && received == 'b');

    REQUIRE(close(receiver) == 0);
    REQUIRE(close(sender) == 0);
    REQUIRE(lstat("endpoint", &st) == 0 && S_ISSOCK(st.st_mode));
    REQUIRE(unlink("endpoint") == 0);
    REQUIRE(lstat("endpoint", &st) == -1 && errno == ENOENT);
    REQUIRE(chdir("/") == 0);
    return EXIT_SUCCESS;
}

int main(void)
{
    char directory[] = "/tmp/starry-unix-path.XXXXXX";
    REQUIRE(mkdtemp(directory) != NULL);
    if (geteuid() == 0) {
        REQUIRE(chown(directory, 1000, 1000) == 0);
    }

    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        return run_as_non_root(directory);
    }

    int status;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited == -1 && errno == EINTR);
    REQUIRE(waited == child);

    /* Keep the parent's credentials for cleanup: guest /tmp may be 0755. */
    REQUIRE(rmdir(directory) == 0);
    REQUIRE(WIFEXITED(status));
    return WEXITSTATUS(status);
}
