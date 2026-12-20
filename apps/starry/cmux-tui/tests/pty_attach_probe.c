#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000LL + ts.tv_nsec / 1000000LL;
}

static size_t count_occurrences(const char *haystack, size_t hay_len, const char *needle) {
    size_t needle_len = strlen(needle);
    size_t count = 0;
    if (needle_len == 0 || hay_len < needle_len) {
        return 0;
    }
    for (size_t i = 0; i + needle_len <= hay_len; ++i) {
        if (memcmp(haystack + i, needle, needle_len) == 0) {
            ++count;
        }
    }
    return count;
}

static int write_all(int fd, const void *buf, size_t len) {
    const char *p = (const char *)buf;
    while (len > 0) {
        ssize_t n = write(fd, p, len);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        p += (size_t)n;
        len -= (size_t)n;
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 4 && argc != 5) {
        fprintf(stderr, "usage: %s <cmux-tui-bin> <session> <expected-marker> [terminal-id]\n", argv[0]);
        return 2;
    }
    const char *cmux_bin = argv[1];
    const char *session = argv[2];
    const char *marker = argv[3];
    const char *terminal_id = (argc == 5) ? argv[4] : NULL;

    int master_fd = posix_openpt(O_RDWR | O_NOCTTY | O_CLOEXEC);
    if (master_fd < 0) {
        perror("posix_openpt");
        return 1;
    }
    if (grantpt(master_fd) != 0 || unlockpt(master_fd) != 0) {
        perror("grantpt/unlockpt");
        close(master_fd);
        return 1;
    }
    char slave_name[128];
    if (ptsname_r(master_fd, slave_name, sizeof(slave_name)) != 0) {
        perror("ptsname_r");
        close(master_fd);
        return 1;
    }
    int slave_fd = open(slave_name, O_RDWR | O_NOCTTY | O_CLOEXEC);
    if (slave_fd < 0) {
        perror("open slave pty");
        close(master_fd);
        return 1;
    }

    struct winsize ws = {
        .ws_row = 30,
        .ws_col = 100,
        .ws_xpixel = 800,
        .ws_ypixel = 480,
    };
    if (ioctl(slave_fd, TIOCSWINSZ, &ws) != 0) {
        perror("ioctl TIOCSWINSZ");
        close(slave_fd);
        close(master_fd);
        return 1;
    }

    pid_t pid = fork();
    if (pid < 0) {
        perror("fork");
        close(slave_fd);
        close(master_fd);
        return 1;
    }
    if (pid == 0) {
        close(master_fd);
        if (setsid() < 0) {
            _exit(126);
        }
        if (ioctl(slave_fd, TIOCSCTTY, 0) < 0) {
            _exit(125);
        }
        if (dup2(slave_fd, STDIN_FILENO) < 0 ||
            dup2(slave_fd, STDOUT_FILENO) < 0 ||
            dup2(slave_fd, STDERR_FILENO) < 0) {
            _exit(124);
        }
        if (slave_fd > STDERR_FILENO) {
            close(slave_fd);
        }
        setenv("TERM", "xterm-256color", 1);
        if (terminal_id != NULL) {
            execl(cmux_bin, cmux_bin, "attach", "--session", session, "--terminal", terminal_id, (char *)NULL);
        } else {
            execl(cmux_bin, cmux_bin, "attach", "--session", session, (char *)NULL);
        }
        _exit(127);
    }

    close(slave_fd);
    (void)ioctl(master_fd, TIOCSWINSZ, &ws);
    (void)kill(pid, SIGWINCH);

    size_t cap = 262144;
    char *acc = (char *)malloc(cap);
    if (!acc) {
        kill(pid, SIGKILL);
        waitpid(pid, NULL, 0);
        close(master_fd);
        return 1;
    }
    size_t acc_len = 0;
    size_t kb_answered = 0;
    size_t da_answered = 0;
    size_t osc10_answered = 0;
    size_t osc11_answered = 0;
    int seen_marker = 0;
    int sent_detach = 0;

    char session_tag[128];
    snprintf(session_tag, sizeof(session_tag), "[%s]", session);

    long long deadline = now_ms() + 30000LL;
    while (now_ms() < deadline) {
        int status = 0;
        pid_t w = waitpid(pid, &status, WNOHANG);
        if (w == pid) {
            free(acc);
            close(master_fd);
            if (sent_detach && seen_marker && WIFEXITED(status) && WEXITSTATUS(status) == 0) {
                printf("PTY_ATTACH_DETACH_OK marker=%s\n", marker);
                return 0;
            }
            fprintf(stderr, "attach child exited early (seen_marker=%d sent_detach=%d status=0x%x)\n",
                    seen_marker, sent_detach, status);
            return 1;
        }

        struct pollfd pfd = { .fd = master_fd, .events = POLLIN };
        int pr = poll(&pfd, 1, 100);
        if (pr > 0 && (pfd.revents & POLLIN)) {
            char chunk[16384];
            ssize_t n = read(master_fd, chunk, sizeof(chunk));
            if (n > 0) {
                if (acc_len + (size_t)n + 1 > cap) {
                    cap *= 2;
                    char *next = (char *)realloc(acc, cap);
                    if (!next) {
                        break;
                    }
                    acc = next;
                }
                memcpy(acc + acc_len, chunk, (size_t)n);
                acc_len += (size_t)n;
                acc[acc_len] = '\0';

                size_t kb_q = count_occurrences(acc, acc_len, "\x1b[?u");
                while (kb_answered < kb_q) {
                    (void)write_all(master_fd, "\x1b[?29u", 6);
                    ++kb_answered;
                }
                size_t da_q = count_occurrences(acc, acc_len, "\x1b[c");
                while (da_answered < da_q) {
                    (void)write_all(master_fd, "\x1b[?1;2c", 7);
                    ++da_answered;
                }
                size_t c10_q = count_occurrences(acc, acc_len, "\x1b]10;?\x1b\\");
                while (osc10_answered < c10_q) {
                    (void)write_all(master_fd, "\x1b]10;rgb:d8d8/d9d9/dada\x1b\\", 25);
                    ++osc10_answered;
                }
                size_t c11_q = count_occurrences(acc, acc_len, "\x1b]11;?\x1b\\");
                while (osc11_answered < c11_q) {
                    (void)write_all(master_fd, "\x1b]11;rgb:1313/1414/1515\x1b\\", 25);
                    ++osc11_answered;
                }

                if (!seen_marker &&
                    (terminal_id != NULL || count_occurrences(acc, acc_len, session_tag) > 0) &&
                    count_occurrences(acc, acc_len, marker) > 0) {
                    seen_marker = 1;
                }
            }
        }

        if (seen_marker && !sent_detach) {
            /* Enhanced CSI-u Ctrl-b followed by d detaches cmux-tui cleanly. */
            if (write_all(master_fd, "\x1b[98;5u\x1b[100u", 13) == 0) {
                sent_detach = 1;
            }
        }
    }

    fprintf(stderr, "attach probe timed out (seen_marker=%d sent_detach=%d bytes=%zu)\n",
            seen_marker, sent_detach, acc_len);
    kill(pid, SIGKILL);
    waitpid(pid, NULL, 0);
    free(acc);
    close(master_fd);
    return 1;
}
