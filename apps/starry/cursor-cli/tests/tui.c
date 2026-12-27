#define _GNU_SOURCE
#include <dirent.h>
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

#ifndef TURN_MS
#define TURN_MS 45000
#endif
#ifndef START_MS
#define START_MS 60000
#endif
#ifndef EXIT_MS
#define EXIT_MS 30000
#endif

#define FIRST_PROMPT "CURSOR_TUI_FIRST_PROMPT"
#define SECOND_PROMPT "CURSOR_TUI_SECOND_PROMPT"
#define FIRST_REPLY "CURSOR_TUI_FIRST_REPLY"
#define SECOND_REPLY "CURSOR_TUI_SECOND_REPLY"

static volatile sig_atomic_t interrupted;
static int master;
static char transcript[1024 * 1024], text[sizeof(transcript) + 1];
static size_t used, printed;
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

/* All I/O in one step shares one deadline, including terminal replies. */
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

/* Never reuse output from an earlier step. */
static size_t text_start;

static void begin_step(int budget)
{
    deadline = now_ms() + budget;
    text_start = printed;
}

static int drain_terminal(void)
{
    static enum { PLAIN, ESCAPE, OSC, OSC_ESCAPE } state;
    int r = ready(POLLIN);
    if (r <= 0)
        return r;
    ssize_t n = read(master, transcript + used, sizeof(transcript) - used);
    if (n < 0 && (errno == EINTR || errno == EAGAIN))
        return 0;
    if (n <= 0)
        return -1;
    size_t end = used + (size_t)n;
    for (; used < end; ++used) {
        char c = transcript[used];
        if (state == OSC || state == OSC_ESCAPE) {
            if (c == '\a' || (state == OSC_ESCAPE && c == '\\'))
                state = PLAIN;
            else
                state = c == '\033' ? OSC_ESCAPE : OSC;
            continue;
        }
        if (state == ESCAPE && c == ']') {
            state = OSC;
            continue;
        }
        if (state == ESCAPE)
            text[printed++] = '\033';
        state = c == '\033' ? ESCAPE : PLAIN;
        if (state == PLAIN)
            text[printed++] = c;
        /* A bare PTY needs an explicit reply to the cursor position query. */
        if (c == 'n' && printed >= 4 && !memcmp(text + printed - 4, "\033[6n", 4)
            && send_keys("\033[1;1R"))
            return -1;
    }
    return 0;
}

static void dump_escaped(FILE *out)
{
    size_t limit = used < 8192 ? used : 8192;
    for (size_t i = 0; i < limit; ++i) {
        unsigned char c = (unsigned char)transcript[i];
        if (c == '\n' || c == '\r' || c == '\t')
            fputc(c, out);
        else if (c >= 32 && c < 127)
            fputc(c, out);
        else
            fprintf(out, "\\x%02x", c);
    }
    fputc('\n', out);
}

static int wait_for(const char *marker)
{
    while (!interrupted && now_ms() < deadline) {
        if (memmem(text + text_start, printed - text_start, marker, strlen(marker)))
            return 0;
        if (drain_terminal())
            break;
    }
    fprintf(stderr, "Cursor PTY step failed: expected %s, size=%zu, signal=%d\n",
            marker, printed - text_start, (int)interrupted);
    return -1;
}

static int run_turn(const char *prompt, const char *reply)
{
    begin_step(TURN_MS);
    if (send_keys(prompt))
        return -1;
    /* The input line must echo before Enter submits it.  Writing the text and
     * the carriage return in one chunk was observed to leave the text in the
     * composer without submitting it. */
    if (wait_for(prompt))
        return -1;
    if (send_keys("\r"))
        return -1;
    return wait_for(reply);
}

static int termios_equal(const struct termios *a, const struct termios *b)
{
    return a->c_iflag == b->c_iflag && a->c_oflag == b->c_oflag &&
           a->c_cflag == b->c_cflag && a->c_lflag == b->c_lflag &&
           !memcmp(a->c_cc, b->c_cc, NCCS) &&
           cfgetispeed(a) == cfgetispeed(b) && cfgetospeed(a) == cfgetospeed(b);
}

/* After the leader exits, only our adopted children may still need a signal.
 * A zero WNOHANG result proves parentage and pins that PID until we reap it. */
static void signal_adopted(int sig, int64_t until)
{
    DIR *proc = opendir("/proc");
    if (!proc)
        return;
    struct dirent *entry;
    while (now_ms() < until && (entry = readdir(proc))) {
        pid_t pid = atoi(entry->d_name);
        if (pid > 0 && waitpid(pid, NULL, WNOHANG) == 0)
            kill(pid, sig);
    }
    closedir(proc);
}

static int cleanup(pid_t leader)
{
    /* Continue cleanup even on repeated TERM/INT, within fixed phase limits. */
    for (int phase = 0; phase < 2; ++phase) {
        int sig = phase ? SIGKILL : SIGTERM;
        int64_t until = now_ms() + (phase ? 2000 : 1000);
        if (leader > 0) {
            kill(-leader, sig);
            kill(leader, sig); /* May still be between fork and login_tty. */
        }
        while (now_ms() < until) {
            pid_t pid = waitpid(-1, NULL, WNOHANG);
            if (pid < 0) {
                if (errno == EINTR)
                    continue;
                if (errno == ECHILD)
                    return 0;
                perror("reap PTY session");
                return -1;
            }
            if (pid > 0) {
                if (pid == leader)
                    leader = 0;
                continue;
            }
            if (!leader)
                signal_adopted(sig, until);
            poll(NULL, 0, 20);
        }
    }
    fputs("Timed out reaping PTY session\n", stderr);
    return -1;
}

static int finish(pid_t *child, int slave, const struct termios *before)
{
    struct termios after = {0};
    begin_step(EXIT_MS);
    if (send_keys("/exit") || wait_for("/exit") || send_keys("\r"))
        return -1;
    while (!interrupted && now_ms() < deadline) {
        int status;
        pid_t done = waitpid(*child, &status, WNOHANG);
        if (done == *child) {
            *child = 0;
            if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
                fprintf(stderr, "Cursor exit failed (status=%d)\n", status);
                return -1;
            }
            if (tcgetattr(slave, &after) || !termios_equal(before, &after)) {
                fputs("Cursor did not restore terminal attributes\n", stderr);
                return -1;
            }
            return 0;
        }
        if (done < 0 && errno != EINTR) {
            perror("wait for Cursor exit");
            return -1;
        }
        if (drain_terminal())
            break;
    }
    fputs("Cursor exit interrupted or timed out\n", stderr);
    return -1;
}

int main(int argc, char **argv)
{
    if (argc != 2) {
        fputs("Usage: cursor-tui-drive CURSOR_AGENT\n", stderr);
        return 2;
    }
    struct winsize size = {.ws_row = 40, .ws_col = 120};
    /* TCGETS can leave the unused tail of libc's c_cc array untouched. */
    struct termios before = {0};
    int slave;
    struct sigaction action = {.sa_handler = request_stop};
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGTERM, &action, NULL) || sigaction(SIGINT, &action, NULL) ||
        prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) ||
        openpty(&master, &slave, NULL, NULL, &size) || tcgetattr(slave, &before) ||
        fcntl(master, F_SETFL, O_NONBLOCK) < 0) {
        perror("prepare PTY");
        return 1;
    }
    pid_t child = fork();
    if (child < 0) {
        perror("fork");
        return 1;
    }
    if (child == 0) {
        action.sa_handler = SIG_DFL;
        close(master);
        if (sigaction(SIGTERM, &action, NULL) || sigaction(SIGINT, &action, NULL) ||
            login_tty(slave)) {
            perror("start PTY session");
            _exit(1);
        }
        execl(argv[1], argv[1], "--disable-auto-update", "--trust", "--force",
              (char *)NULL);
        perror("exec Cursor Agent");
        _exit(127);
    }

    begin_step(START_MS);
    /* The TUI renders the version header before switching stdin to raw mode
     * and enabling bracketed paste.  That pair of markers means the composer
     * is ready for typed input. */
    int failed = wait_for("Cursor Agent") || wait_for("\033[?2004h") ||
                 run_turn(FIRST_PROMPT, FIRST_REPLY) ||
                 run_turn(SECOND_PROMPT, SECOND_REPLY) ||
                 finish(&child, slave, &before);
    if (cleanup(child))
        failed = 1;
    close(slave);
    close(master);
    const char *log_path = getenv("CURSOR_CLI_TUI_LOG");
    if (!log_path || !*log_path)
        log_path = "../tui.log";
    FILE *log = fopen(log_path, "wb");
    if (log) {
        fwrite(transcript, 1, used, log);
        fclose(log);
    } else {
        perror("open TUI transcript");
    }
    if (failed || interrupted) {
        fprintf(stderr, "Cursor TUI failed (signal=%d)\n", (int)interrupted);
        dump_escaped(stderr);
        return 1;
    }
    return 0;
}
