/*
 * Minimal setsid(1) for the Nodecode guest.
 *
 * The Alpine base image carries BusyBox setsid, which has neither util-linux's
 * -w (wait for the program) nor -f (fork and detach).  Nodecode wraps every
 * eval shell as `setsid -w ...` and detached children as `setsid -f ...`, so
 * this shim implements exactly those two contracts on top of setsid(2).
 *
 * -w / no option: call setsid in this process and exec, so the tracked PID is
 *                 the session and process-group leader; if the spawn already
 *                 made the child a group leader, setsid returns EPERM, and a
 *                 non-session leader detaches /dev/tty with TIOCNOTTY before
 *                 exec, keeping the tracked PID as that group's leader.
 *                 Fork only when setsid fails for another reason.
 * -f:            fork, setsid in the child, exec, and let the parent exit 0.
 * -f -w:         both flags are independent; -w keeps the process waiting and
 *                returning the child's status regardless of flag order.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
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

static void detach_controlling_tty(void) {
    /* A non-session leader cannot call setsid(2), so detach its inherited
     * controlling terminal directly.  ENXIO means there is no controlling
     * terminal to drop. */
    int fd = open("/dev/tty", O_RDWR | O_NOCTTY);
    if (fd < 0) {
        if (errno != ENXIO) {
            perror("setsid: open /dev/tty");
        }
        return;
    }
    if (ioctl(fd, TIOCNOTTY, 0) < 0 && errno != ENXIO) {
        perror("setsid: TIOCNOTTY");
    }
    close(fd);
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

    if (wait_child) {
        /* Lead the session in this process so the tracked PID is also the
         * process-group leader: kill-tree(-pid) then reaches the shell and
         * everything it starts.  A forked wrapper would leave the tracked PID
         * outside the new group.  Nodecode's spawn already puts the child in a
         * process group of its own, so setsid(2) can refuse with EPERM; the
         * tracked PID is already that group's leader, and exec in place is
         * still correct.  A non-session leader must drop the inherited
         * controlling terminal first, as session-argv's /dev/tty isolation
         * requires; ENXIO from /dev/tty means it is already detached.  Fork
         * only if setsid fails for another reason. */
        if (setsid() >= 0) {
            execvp(argv[index], argv + index);
            perror("setsid: exec");
            return 127;
        }
        if (errno == EPERM && getpgrp() == getpid()) {
            if (getsid(0) != getpid()) {
                detach_controlling_tty();
            }
            execvp(argv[index], argv + index);
            perror("setsid: exec");
            return 127;
        }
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
