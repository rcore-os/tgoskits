// SPDX-License-Identifier: GPL-2.0-only
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <stdio.h>
#include <sys/mount.h>
#include <sys/random.h>
#include <sys/wait.h>
#include <unistd.h>

static int check_getrandom_without_devices(void) {
    if (unshare(CLONE_NEWNS) < 0 ||
        mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0 ||
        mount("tmpfs", "/dev", "tmpfs", 0, NULL) < 0) {
        perror("set up private /dev");
        return 1;
    }

    if (access("/dev/random", F_OK) == 0 || errno != ENOENT ||
        access("/dev/urandom", F_OK) == 0 || errno != ENOENT) {
        fputs("random devices must be absent in the private namespace\n", stderr);
        return 1;
    }

    unsigned char bytes[32];
    const unsigned int flags[] = {0, GRND_RANDOM, GRND_NONBLOCK, GRND_INSECURE};
    for (size_t i = 0; i < sizeof(flags) / sizeof(flags[0]); ++i) {
        if (getrandom(bytes, sizeof(bytes), flags[i]) != (ssize_t)sizeof(bytes)) {
            perror("getrandom with private /dev");
            return 1;
        }
    }
    return 0;
}

int main(void) {
    pid_t child = fork();
    if (child < 0) {
        perror("fork");
        return 1;
    }
    if (child == 0) {
        _exit(check_getrandom_without_devices());
    }

    int status;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        return 1;
    }
    puts("GETRANDOM_WITHOUT_DEVICES_PASSED");
    return 0;
}
