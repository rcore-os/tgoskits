/*
 * Minimal setsid(1) for the Nodecode guest.
 *
 * The Alpine base image carries BusyBox setsid, which has neither util-linux's
 * -w (wait for the program) nor -f (fork and detach).  Nodecode wraps every
 * eval shell as `setsid -w ...` and detached children as `setsid -f ...`, so
 * this shim implements exactly those two contracts on top of setsid(2).
 *
 * -w / no option: fork, setsid in the child, exec, and return the child's
 *                 status from the parent.
 * -f:            fork, setsid in the child, exec, and let the parent exit 0.
 * -f -w:         both flags are independent; -w keeps the parent waiting and
 *                returning the child's status regardless of flag order.
 */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int usage(const char *message) {
    if (message) {
        fprintf(stderr, "setsid: %s\n", message);
    }
    fprintf(stderr, "usage: setsid [-w] [-f] PROG ARGS...\n");
    return 127;
}

int main(int argc, char **argv) {
    int wait_child = 1;
    int detach = 0;
    int wait_explicit = 0;
    int index = 1;

    while (index < argc) {
        if (strcmp(argv[index], "-w") == 0) {
            wait_explicit = 1;
            wait_child = 1;
            index++;
        } else if (strcmp(argv[index], "-f") == 0) {
            detach = 1;
            index++;
        } else if (strcmp(argv[index], "--") == 0) {
            index++;
            break;
        } else if (argv[index][0] == '-' && argv[index][1] != '\0') {
            return usage("unsupported option");
        } else {
            break;
        }
    }
    if (index >= argc) {
        return usage("missing program");
    }
    if (detach && !wait_explicit) {
        wait_child = 0;
    }

    pid_t pid = fork();
    if (pid < 0) {
        perror("setsid: fork");
        return 127;
    }
    if (pid == 0) {
        if (setsid() < 0) {
            perror("setsid: setsid");
            _exit(127);
        }
        execvp(argv[index], argv + index);
        perror("setsid: exec");
        _exit(127);
    }

    if (!wait_child) {
        return 0;
    }

    int status = 0;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) {
            perror("setsid: waitpid");
            return 127;
        }
    }
    if (WIFEXITED(status)) {
        return WEXITSTATUS(status);
    }
    if (WIFSIGNALED(status)) {
        return 128 + WTERMSIG(status);
    }
    return 127;
}
