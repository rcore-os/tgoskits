#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pty.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
#include <utmp.h>

#define START_MS 600000
#define TURN_MS 300000
#define EXIT_MS 60000

static volatile sig_atomic_t interrupted;
static int master = -1;
static char transcript[4 * 1024 * 1024];
static size_t used;
static size_t last_marker_end;
static int64_t deadline;

static void request_stop(int sig)
{
    interrupted = sig;
}

static int64_t now_ms(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (int64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static int ready(short events)
{
    struct pollfd p = {.fd = master, .events = events};
    int64_t left = deadline - now_ms();
    if (interrupted || left <= 0)
        return -1;
    int n = poll(&p, 1, left < 50 ? (int)left : 50);
    if (n < 0 && errno == EINTR)
        return 0;
    if (interrupted || now_ms() >= deadline || n < 0 || (n && !(p.revents & events)))
        return -1;
    return n;
}

static int send_keys(const char *keys)
{
    size_t remaining = strlen(keys);
    while (remaining) {
        int r = ready(POLLOUT);
        if (r < 0)
            return -1;
        if (!r)
            continue;
        ssize_t n = write(master, keys, remaining);
        if (n < 0 && (errno == EINTR || errno == EAGAIN))
            continue;
        if (n <= 0)
            return -1;
        keys += n;
        remaining -= (size_t)n;
    }
    return 0;
}

/* Read from the PTY, keep the raw transcript, and answer cursor queries. */
static int drain_terminal(void)
{
    int r = ready(POLLIN);
    if (r <= 0)
        return r;
    char buf[8192];
    ssize_t n = read(master, buf, sizeof(buf));
    if (n < 0 && (errno == EINTR || errno == EAGAIN))
        return 0;
    if (n <= 0)
        return -1;
    for (ssize_t i = 0; i < n; ++i) {
        if (used + 1 < sizeof(transcript))
            transcript[used++] = buf[i];
    }
    if (memmem(buf, (size_t)n, "\033[6n", 4) && send_keys("\033[1;1R"))
        return -1;
    return 0;
}

static int contains(const char *marker)
{
    size_t len = strlen(marker);
    return used >= len && memmem(transcript, used, marker, len) != NULL;
}

static int wait_for_from(const char *marker, size_t from, int64_t budget)
{
    size_t len = strlen(marker);
    deadline = now_ms() + budget;
    while (now_ms() < deadline && !interrupted) {
        if (used >= from + len) {
            void *found = memmem(transcript + from, used - from, marker, len);
            if (found) {
                last_marker_end = (char *)found - transcript + len;
                return 0;
            }
        }
        if (drain_terminal())
            break;
    }
    fprintf(stderr, "PTY step failed: expected %s (signal=%d)\n", marker,
            (int)interrupted);
    return -1;
}

static int wait_for(const char *marker, int64_t budget)
{
    return wait_for_from(marker, 0, budget);
}

static int wait_any(const char *first, const char *second, int64_t budget,
                    int *which)
{
    deadline = now_ms() + budget;
    while (now_ms() < deadline && !interrupted) {
        if (contains(first)) {
            *which = 0;
            return 0;
        }
        if (contains(second)) {
            *which = 1;
            return 0;
        }
        if (drain_terminal())
            break;
    }
    fputs("PTY startup failed: neither trust dialog nor main prompt appeared\n",
          stderr);
    return -1;
}

static int send_prompt(const char *text)
{
    deadline = now_ms() + 10000;
    if (send_keys("\033[200~") || send_keys(text) || send_keys("\033[201~"))
        return -1;
    deadline = now_ms() + 1000;
    while (now_ms() < deadline && !interrupted) {
        if (drain_terminal())
            break;
    }
    deadline = now_ms() + 10000;
    return send_keys("\r");
}

static int termios_equal(const struct termios *a, const struct termios *b)
{
    return a->c_iflag == b->c_iflag && a->c_oflag == b->c_oflag &&
           a->c_cflag == b->c_cflag && a->c_lflag == b->c_lflag &&
           !memcmp(a->c_cc, b->c_cc, NCCS) &&
           cfgetispeed(a) == cfgetispeed(b) &&
           cfgetospeed(a) == cfgetospeed(b);
}

/* After the leader exits, only our adopted children may still exist. */
static int wait_children(int64_t budget)
{
    int64_t until = now_ms() + budget;
    for (;;) {
        pid_t pid = waitpid(-1, NULL, WNOHANG);
        if (pid > 0)
            continue;
        if (pid < 0) {
            if (errno == EINTR)
                continue;
            return errno == ECHILD ? 0 : -1;
        }
        if (now_ms() >= until)
            return -1;
        poll(NULL, 0, 20);
    }
}

static int reap_session(pid_t leader)
{
    for (int phase = 0; phase < 2; ++phase) {
        int sig = phase ? SIGKILL : SIGTERM;
        int64_t until = now_ms() + (phase ? 2000 : 1000);
        if (leader > 0) {
            kill(-leader, sig);
            kill(leader, sig);
        }
        while (now_ms() < until) {
            pid_t pid = waitpid(-1, NULL, WNOHANG);
            if (pid > 0) {
                if (pid == leader)
                    leader = 0;
                continue;
            }
            if (pid < 0) {
                if (errno == EINTR)
                    continue;
                if (errno == ECHILD)
                    return 0;
                return -1;
            }
            poll(NULL, 0, 20);
        }
    }
    return -1;
}

int main(int argc, char **argv)
{
    if (argc != 2) {
        fputs("Usage: codebuddy-tui-drive CODEBUDDY_BINARY\n", stderr);
        return 2;
    }
    const char *cli = argv[1];
    struct winsize size = {.ws_row = 40, .ws_col = 120};
    struct termios before = {0};
    int slave = -1;
    struct sigaction action = {.sa_handler = request_stop};
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGTERM, &action, NULL) || sigaction(SIGINT, &action, NULL) ||
        prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) ||
        openpty(&master, &slave, NULL, NULL, &size) ||
        tcgetattr(slave, &before) || fcntl(master, F_SETFL, O_NONBLOCK) < 0) {
        perror("prepare PTY");
        return 1;
    }

    pid_t leader = fork();
    if (leader < 0) {
        perror("fork");
        return 1;
    }
    if (leader == 0) {
        action.sa_handler = SIG_DFL;
        close(master);
        if (sigaction(SIGTERM, &action, NULL) || sigaction(SIGINT, &action, NULL) ||
            login_tty(slave)) {
            perror("start PTY session");
            _exit(1);
        }
        execl(cli, cli, "--model", "mock", "--no-session-persistence", (char *)NULL);
        perror("exec CodeBuddy");
        _exit(127);
    }

    int failed = 0;
    int which = -1;
    if (wait_any("Do you trust the files in this folder?",
                 "for shortcuts", START_MS, &which)) {
        failed = 1;
    }
    if (!failed && which == 0) {
        deadline = now_ms() + 10000;
        if (send_keys("\r") || wait_for("for shortcuts", START_MS))
            failed = 1;
    }
    if (!failed) {
        struct termios during = {0};
        if (tcgetattr(slave, &during) == 0) {
            fprintf(stderr,
                    "TUI_TERMIOS during icanon=%d echo=%d isig=%d iexten=%d "
                    "vmin=%u vtime=%u\n",
                    (during.c_lflag & ICANON) != 0, (during.c_lflag & ECHO) != 0,
                    (during.c_lflag & ISIG) != 0, (during.c_lflag & IEXTEN) != 0,
                    (unsigned)during.c_cc[VMIN], (unsigned)during.c_cc[VTIME]);
        }
    }
    if (!failed) {
        if (send_prompt("TUI_FIRST_PROMPT") ||
            wait_for("MOCK_TUI_REPLY_ONE", TURN_MS) ||
            wait_for_from("Worked for", last_marker_end, TURN_MS))
            failed = 1;
    }
    if (!failed) {
        if (send_prompt("TUI_SECOND_PROMPT") ||
            wait_for("MOCK_TUI_REPLY_TWO_HISTORY_OK", TURN_MS) ||
            wait_for_from("Worked for", last_marker_end, TURN_MS))
            failed = 1;
    }

    int status = 0;
    int child_exited = 0;
    const char *exit_method = "none";
    if (!failed) {
        /* Let the second turn finish rendering before leaving the TUI. */
        int64_t settle = now_ms() + 1000;
        deadline = settle;
        while (now_ms() < settle && !interrupted) {
            if (drain_terminal())
                break;
        }
        /* /exit is a documented normal session termination command. */
        if (send_prompt("/exit"))
            failed = 1;
    }
    if (!failed) {
        int64_t end = now_ms() + EXIT_MS;
        deadline = end;
        while (now_ms() < end && !interrupted) {
            pid_t done = waitpid(leader, &status, WNOHANG);
            if (done == leader) {
                child_exited = 1;
                exit_method = "slash-exit";
                break;
            }
            if (done < 0 && errno != EINTR) {
                failed = 1;
                break;
            }
            if (drain_terminal()) {
                done = waitpid(leader, &status, WNOHANG);
                if (done == leader) {
                    child_exited = 1;
                    exit_method = "slash-exit";
                    break;
                }
                if (now_ms() >= end)
                    break;
            }
        }
    }
    if (!failed && !child_exited) {
        /* Fallback: the documented double Ctrl-D exit path. */
        for (int attempt = 0;
             attempt < 4 && !child_exited && !failed && !interrupted;
             ++attempt) {
            deadline = now_ms() + EXIT_MS;
            if (send_keys("\004")) {
                failed = 1;
                break;
            }
            int64_t gap = now_ms() + 300;
            deadline = gap;
            while (now_ms() < gap && !interrupted) {
                if (drain_terminal())
                    break;
            }
            deadline = now_ms() + EXIT_MS;
            if (send_keys("\004")) {
                failed = 1;
                break;
            }
            int64_t end = now_ms() + 10000;
            deadline = end;
            while (now_ms() < end && !interrupted) {
                pid_t done = waitpid(leader, &status, WNOHANG);
                if (done == leader) {
                    child_exited = 1;
                    exit_method = "ctrl-d";
                    break;
                }
                if (done < 0 && errno != EINTR) {
                    failed = 1;
                    break;
                }
                if (drain_terminal()) {
                    done = waitpid(leader, &status, WNOHANG);
                    if (done == leader) {
                        child_exited = 1;
                        exit_method = "ctrl-d";
                        break;
                    }
                    if (now_ms() >= end)
                        break;
                }
            }
        }
        if (!failed) {
            if (!child_exited) {
                fputs("CodeBuddy did not exit after /exit or Ctrl-D\n", stderr);
                failed = 1;
            } else if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
                fprintf(stderr, "CodeBuddy exit failed (status=%d)\n", status);
                failed = 1;
            }
        }
    } else if (!failed) {
        if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            fprintf(stderr, "CodeBuddy exit failed (status=%d)\n", status);
            failed = 1;
        } else {
            fprintf(stderr, "TUI_EXIT_METHOD=%s\n", exit_method);
        }
    }
    if (!failed) {
        struct termios after = {0};
        if (tcgetattr(slave, &after) || !termios_equal(&before, &after)) {
            fputs("CodeBuddy did not restore terminal attributes\n", stderr);
            failed = 1;
        }
    }
    if (!failed && wait_children(5000)) {
        fputs("CodeBuddy left child processes behind\n", stderr);
        failed = 1;
    }
    if (!failed && kill(-leader, 0) == 0) {
        fputs("CodeBuddy process group is still alive\n", stderr);
        failed = 1;
    }

    if (failed) {
        fprintf(stderr, "TUI_DIAG worked_for=%d ctrl_d_notice=%d bytes=%zu\n",
                contains("Worked for"), contains("Press Ctrl + D again to exit"),
                used);
        if (leader > 0)
            reap_session(leader);
    }

    const char *log_path = getenv("CODEBUDDY_TUI_LOG");
    if (!log_path || !*log_path)
        log_path = "/tmp/codebuddy-tui-raw.log";
    FILE *log = fopen(log_path, "wb");
    if (log) {
        fwrite(transcript, 1, used, log);
        fclose(log);
    }
    close(slave);
    close(master);
    if (failed || interrupted) {
        size_t start = used > 4000 ? used - 4000 : 0;
        fwrite(transcript + start, 1, used - start, stderr);
        fputc('\n', stderr);
        fprintf(stderr, "CodeBuddy TUI failed (signal=%d)\n", (int)interrupted);
        return 1;
    }
    fputs("CODEBUDDY_TUI_DRIVER_OK termios_restored=1 children_reaped=1\n",
          stderr);
    return 0;
}
