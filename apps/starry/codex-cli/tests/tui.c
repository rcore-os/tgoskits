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
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
#include <utmp.h>

#ifndef TURN_MS
#define TURN_MS 45000
#endif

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

/* All I/O in one turn shares the same deadline, including terminal replies. */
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

/* Keep parser state across reads, but never reuse output from an earlier turn. */
static size_t turn_start, text_start;
static const char *expected_osc;
static int notified;

static void expect_output(const char *notification)
{
    turn_start = used;
    text_start = printed;
    expected_osc = notification;
    notified = 0;
}

static void begin_step(const char *notification, int budget)
{
    deadline = now_ms() + budget;
    expect_output(notification);
}

static int drain_terminal(void)
{
    static enum { PLAIN, ESCAPE, OSC, OSC_ESCAPE } state;
    static size_t start;
    int r = ready(POLLIN);
    if (r < 0)
        return -1;
    if (r == 0)
        return 0;
    if (used >= sizeof(transcript))
        return -1;
    ssize_t n = read(master, transcript + used, sizeof(transcript) - used);
    if (n < 0 && (errno == EINTR || errno == EAGAIN))
        return 0;
    if (n <= 0)
        return -1;
    size_t end = used + (size_t)n;
    for (; used < end; ++used) {
        char c = transcript[used];
        if (state == OSC || state == OSC_ESCAPE) {
            /* OSC ends at BEL or ST (ESC followed by backslash). */
            if (c == '\a' || (state == OSC_ESCAPE && c == '\\')) {
                size_t len = used - start - 2 - (c != '\a');
                if (expected_osc && start >= turn_start && len == strlen(expected_osc) &&
                    !memcmp(transcript + start + 2, expected_osc, len))
                    notified = 1;
                state = PLAIN;
            } else {
                state = c == '\033' ? OSC_ESCAPE : OSC;
            }
            continue;
        }
        if (state == ESCAPE && c == ']') {
            start = used - 1;
            state = OSC;
            continue;
        }
        if (state == ESCAPE)
            text[printed++] = '\033';
        state = c == '\033' ? ESCAPE : PLAIN;
        if (state == PLAIN)
            text[printed++] = c;
        /* A cursor query may straddle two steps. Consume it without
         * exposing text from the previous step to the new matcher. */
        if (c == 'n' && printed >= 4 && !memcmp(text + printed - 4, "\033[6n", 4)) {
            printed -= 4;
            if (text_start > printed)
                text_start = printed;
            if (send_keys("\033[1;1R"))
                return -1;
        }
    }
    return 0;
}

static int wait_for(const char *marker)
{
    while (!interrupted && now_ms() < deadline) {
        if (memmem(text + text_start, printed - text_start, marker, strlen(marker)) &&
            (!expected_osc || notified))
            return 0;
        if (drain_terminal())
            break;
    }
    fprintf(stderr, "PTY step failed: expected %s, notification=%d, signal=%d\n",
            marker, notified, (int)interrupted);
    return -1;
}

static int run_turn(const char *prompt, const char *reply, const char *notification)
{
    begin_step(notification, TURN_MS);
    if (send_keys("\033[200~") || send_keys(prompt) || send_keys("\033[201~\r"))
        return -1;
    return wait_for(reply);
}

#define DRAFT_PREFIX "Codex fixture second turn"
#define DRAFT_WORD "KeepThisUnsentDraftIntactAcrossTheTerminalResize"
#define DRAFT_TURN "turn"

static size_t skip_sgr(const char *buf, size_t len, size_t pos)
{
    while (pos + 3 <= len && buf[pos] == '\033' && buf[pos + 1] == '[') {
        size_t p = pos + 2;
        while (p < len && ((buf[p] >= '0' && buf[p] <= '9') || buf[p] == ';'))
            ++p;
        if (p >= len || buf[p] != 'm')
            break;
        pos = p + 1;
    }
    return pos;
}

static int parse_cup(const char *buf, size_t len, size_t pos,
                     unsigned *row, unsigned *col, size_t *next)
{
    if (pos + 4 > len || buf[pos] != '\033' || buf[pos + 1] != '[')
        return 0;
    size_t p = pos + 2;
    unsigned r = 0;
    size_t rdigits = 0;
    while (p < len && buf[p] >= '0' && buf[p] <= '9') {
        if (r > 1000u)
            return 0;
        r = r * 10u + (unsigned)(buf[p] - '0');
        ++rdigits;
        ++p;
    }
    if (!rdigits || p >= len || buf[p] != ';')
        return 0;
    ++p;
    unsigned c = 0;
    size_t cdigits = 0;
    while (p < len && buf[p] >= '0' && buf[p] <= '9') {
        if (c > 1000u)
            return 0;
        c = c * 10u + (unsigned)(buf[p] - '0');
        ++cdigits;
        ++p;
    }
    if (!cdigits || p >= len || buf[p] != 'H' || r == 0 || c == 0)
        return 0;
    *row = r;
    *col = c;
    *next = p + 1;
    return 1;
}

static int match_literal(const char *buf, size_t len, size_t pos,
                         const char *lit, size_t lit_len)
{
    return pos <= len && len - pos >= lit_len && !memcmp(buf + pos, lit, lit_len);
}

/* Check that the end of the draft prefix (`turn`) and the long draft word
 * were redrawn after resize with valid cursor positions on adjacent lines. */
static int match_adjacent_wrap_at(const char *buf, size_t len, size_t pos,
                                  unsigned rows, unsigned cols, size_t word_len)
{
    unsigned row1, col1, row2, col2;
    size_t p;
    if (!parse_cup(buf, len, pos, &row1, &col1, &p))
        return 0;
    p = skip_sgr(buf, len, p);

    static const char turn[] = DRAFT_TURN;
    static const char prefix[] = DRAFT_PREFIX;
    int matched_turn = 0;
    if (match_literal(buf, len, p, turn, sizeof(turn) - 1)) {
        if (col1 >= 1u && col1 + (sizeof(turn) - 1u) - 1u <= cols) {
            p += sizeof(turn) - 1u;
            matched_turn = 1;
        }
    } else if (col1 == 3u && match_literal(buf, len, p, prefix, sizeof(prefix) - 1) &&
               sizeof(prefix) - 1u <= (size_t)cols - 2u) {
        p += sizeof(prefix) - 1u;
        matched_turn = 1;
    }
    if (!matched_turn)
        return 0;

    p = skip_sgr(buf, len, p);
    if (!parse_cup(buf, len, p, &row2, &col2, &p))
        return 0;
    p = skip_sgr(buf, len, p);

    if (row1 >= rows || row2 != row1 + 1u || col2 != 3u ||
        3u + word_len - 1u > cols)
        return 0;

    return match_literal(buf, len, p, DRAFT_WORD, word_len);
}

static int has_wrapped_draft(const char *buf, size_t len, unsigned rows, unsigned cols)
{
    size_t word_len = strlen(DRAFT_WORD);
    if (rows < 2u || cols < 3u + word_len - 1u)
        return 0;
    for (size_t pos = 0; pos < len; ++pos) {
        if (buf[pos] != '\033')
            continue;
        if (match_adjacent_wrap_at(buf, len, pos, rows, cols, word_len))
            return 1;
    }
    return 0;
}

static int wait_for_reflow(unsigned rows, unsigned cols)
{
    int io_error = 0;
    while (!interrupted && now_ms() < deadline) {
        if (has_wrapped_draft(text + text_start, printed - text_start, rows, cols))
            return 0;
        if (drain_terminal()) {
            io_error = 1;
            break;
        }
    }
    fprintf(stderr,
            "PTY step failed: expected wrapped draft reflow after resize (%s), signal=%d\n",
            io_error ? "terminal I/O ended or failed" : "timed out",
            (int)interrupted);
    return -1;
}

/* The last word fits on the first line at 120 columns, but needs its
 * own line at 72. Wait for the reflow before sending another keystroke. */
static int resize_draft(int slave)
{
    struct winsize actual = {0};
    struct winsize narrow = {.ws_row = 24, .ws_col = 72};
    begin_step(NULL, TURN_MS);
    if (send_keys("\033[200~" DRAFT_PREFIX " " DRAFT_WORD "\033[201~") ||
        wait_for(DRAFT_WORD))
        return -1;
    expect_output(NULL);
    if (ioctl(master, TIOCSWINSZ, &narrow) || ioctl(slave, TIOCGWINSZ, &actual)) {
        perror("resize PTY");
        return -1;
    }
    if (actual.ws_row != narrow.ws_row || actual.ws_col != narrow.ws_col) {
        fprintf(stderr, "unexpected PTY size %ux%u\n", actual.ws_col, actual.ws_row);
        return -1;
    }
    if (wait_for_reflow(actual.ws_row, actual.ws_col))
        return -1;
    expect_output("9;FixtureReplyTwo");
    return send_keys("\r") || wait_for("FixtureReplyTwo");
}

static int wait_checkpoint(const char *name)
{
    begin_step(NULL, TURN_MS);
    while (!interrupted && now_ms() < deadline) {
        if (access(name, F_OK) == 0)
            return 0;
        if (drain_terminal())
            break;
    }
    fprintf(stderr, "missing writer checkpoint %s\n", name);
    return -1;
}

/* The writer is a Codex child. Observe it before /exit or harness cleanup. */
static int wait_writer_exit(pid_t writer)
{
    while (!interrupted && now_ms() < deadline) {
        if (kill(writer, 0) < 0)
            return errno == ESRCH ? 0 : -1;
        if (drain_terminal())
            break;
    }
    fprintf(stderr, "writer %d still present before recovery\n", writer);
    return -1;
}

static int run_interrupt(const char *mode)
{
    int control = !strcmp(mode, "control");
    int stop = !strcmp(mode, "stop");
    char prompt[80];
    const char *word = getenv("CODEX_TEST_WORD");
    if (!word || strlen(word) != 40)
        return -1;
    snprintf(prompt, sizeof(prompt), "Remember %s", word);
    if (run_turn(prompt, "Remembered", "9;Remembered") ||
        run_turn("Start the writer", "WriterReady", control ? "9;WriterReady" : NULL) ||
        wait_checkpoint("started"))
        return -1;
    pid_t writer = 0;
    FILE *file = fopen("writer.pid", "r");
    if (!file)
        return -1;
    int read_pid = fscanf(file, "%d", &writer);
    fclose(file);
    if (read_pid != 1 || writer <= 1 || kill(writer, 0))
        return -1;
    if (!control) {
        begin_step(NULL, TURN_MS);
        if (send_keys("\003") || wait_for("interrupted"))
            return -1;
    }
    int fd = open("release", O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd < 0 || close(fd) || wait_checkpoint("progress"))
        return -1;
    if (stop) {
        begin_step(NULL, TURN_MS);
        if (kill(writer, 0) || send_keys("/stop\r") || wait_for("Stopping all background terminals"))
            return -1;
    } else if (wait_checkpoint("finished")) {
        return -1;
    }
    if (wait_writer_exit(writer))
        return -1;
    if (stop && (access("finished", F_OK) == 0 || errno != ENOENT))
        return -1;
    printf("CODEX_WRITER_EXITED mode=%s pid=%d before_recovery\n", mode, writer);
    return run_turn("Recover the numbers and write the remembered word",
                    "Recovered", "9;Recovered");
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
    begin_step(NULL, 30000);
    if (send_keys("/exit") || wait_for("exit Codex") || send_keys("\r"))
        return -1;
    while (!interrupted && now_ms() < deadline) {
        int status;
        pid_t done = waitpid(*child, &status, WNOHANG);
        if (done == *child) {
            *child = 0;
            if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
                fprintf(stderr, "Codex exit failed (status=%d)\n", status);
                return -1;
            }
            if (tcgetattr(slave, &after) || !termios_equal(before, &after)) {
                fputs("Codex did not restore terminal attributes\n", stderr);
                return -1;
            }
            return 0;
        }
        if (done < 0 && errno != EINTR) {
            perror("wait for Codex exit");
            return -1;
        }
        if (drain_terminal())
            break;
    }
    fputs("Codex exit interrupted or timed out\n", stderr);
    return -1;
}

/* Kill only our direct CLI child. A checkpoint holds the writer inside the
 * command until the CLI dies. Reap any adopted children before resuming. */
static int crash_cli(const char *binary)
{
    pid_t child = fork();
    if (child < 0) {
        perror("fork Codex");
        return 1;
    }
    if (!child) {
        if (setsid() >= 0)
            execl(binary, binary, "exec", "--dangerously-bypass-approvals-and-sandbox",
                  "--json", "Append 2 once.", (char *)NULL);
        perror("start Codex");
        _exit(127);
    }

    int sent = 0, killed = 0;
    /* run_step owns the noninteractive timeout, including CLI startup. */
    int64_t start = now_ms();
    while (!interrupted) {
        int status;
        pid_t done = waitpid(child, &status, WNOHANG);
        if (done == child) {
            child = 0;
            killed = sent && WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL;
            if (!killed)
                fprintf(stderr, "Unexpected Codex exit (status=%d)\n", status);
            break;
        }
        if (done < 0) {
            if (errno == EINTR)
                continue;
            perror("wait for Codex");
            if (errno == ECHILD)
                child = 0;
            break;
        }
        if (!sent && access("checkpoint", F_OK) == 0) {
            if (kill(child, SIGKILL)) {
                perror("kill Codex at checkpoint");
                break;
            }
            sent = 1;
            fprintf(stderr, "CODEX_CRASH_CHECKPOINT elapsed_ms=%lld\n",
                    (long long)(now_ms() - start));
        }
        poll(NULL, 0, 20);
    }
    if (!killed)
        fprintf(stderr, "Crash incomplete (sent=%d signal=%d elapsed_ms=%lld)\n",
                sent, (int)interrupted, (long long)(now_ms() - start));
    return cleanup(child) || !killed || interrupted;
}

int main(int argc, char **argv)
{
    const char *mode = argc == 3 ? argv[2] : "tui";
    if ((argc != 2 && argc != 3) ||
        (strcmp(mode, "tui") && strcmp(mode, "control") &&
         strcmp(mode, "interrupt") && strcmp(mode, "stop") && strcmp(mode, "crash"))) {
        fputs("Usage: codex-tui-drive CODEX_BINARY [tui|control|interrupt|stop|crash]\n", stderr);
        return 2;
    }
    struct winsize size = {.ws_row = 40, .ws_col = 120};
    /* TCGETS can leave the unused tail of libc's c_cc array untouched. */
    struct termios before = {0};
    int slave;
    struct sigaction action = {.sa_handler = request_stop};
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGTERM, &action, NULL) || sigaction(SIGINT, &action, NULL) ||
        prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)) {
        perror("prepare Codex supervisor");
        return 1;
    }
    if (!strcmp(mode, "crash"))
        return crash_cli(argv[1]);
    if (openpty(&master, &slave, NULL, NULL, &size) || tcgetattr(slave, &before) ||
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
        execl(argv[1], argv[1], "--dangerously-bypass-approvals-and-sandbox", (char *)NULL);
        perror("exec Codex");
        _exit(127);
    }

    begin_step(NULL, TURN_MS);
    /* Simulate lost focus so Codex reports completed turns via OSC 9. */
    int failed = wait_for("OpenAI Codex") || wait_for("gpt-5.4 default") ||
                 send_keys("\033[O") ||
                 (strcmp(mode, "tui") ? run_interrupt(mode) :
                 run_turn("Codex fixture first turn", "FixtureReplyOne", "9;FixtureReplyOne") ||
                 resize_draft(slave)) ||
                 finish(&child, slave, &before);
    if (cleanup(child))
        failed = 1;
    close(slave);
    close(master);
    FILE *log = fopen("../tui.log", "wb");
    if (log) {
        fwrite(transcript, 1, used, log);
        fclose(log);
    }
    if (failed || interrupted) {
        fprintf(stderr, "Codex PTY failed (signal=%d)\n", (int)interrupted);
        fwrite(transcript, 1, used, stderr);
        return 1;
    }
    return 0;
}
