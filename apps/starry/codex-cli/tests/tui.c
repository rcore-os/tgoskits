#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <pty.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
#include <utmp.h>

static char transcript[1024 * 1024];
static size_t used, scan;
static int master;

static int send_keys(const char *keys)
{
    size_t remaining = strlen(keys);
    while (remaining) {
        ssize_t n = write(master, keys, remaining);
        if (n < 0 && errno == EINTR)
            continue;
        if (n <= 0)
            return -1;
        keys += n;
        remaining -= (size_t)n;
    }
    return 0;
}

static int drain_terminal(void)
{
    struct pollfd input = {.fd = master, .events = POLLIN};
    int ready = poll(&input, 1, 100);
    if (ready < 0)
        return errno == EINTR ? 0 : -1;
    if (ready == 0)
        return 0;
    if (!(input.revents & POLLIN) || used == sizeof(transcript) - 1)
        return -1;
    ssize_t n = read(master, transcript + used, sizeof(transcript) - used - 1);
    if (n <= 0)
        return n < 0 && errno == EINTR ? 0 : -1;
    used += (size_t)n;
    transcript[used] = '\0';

    /* A real xterm answers the cursor position query; a bare PTY does not. */
    for (; scan + 3 < used; ++scan) {
        if (!memcmp(transcript + scan, "\033[6n", 4) && send_keys("\033[1;1R"))
            return -1;
    }
    return 0;
}

static int wait_for(const char *marker)
{
    static const char osc9_prefix[] = "\033]9;";
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    do {
        const char *found = transcript;
        while ((found = strstr(found, marker))) {
            /* A desktop notification can repeat the text we expect on screen. */
            size_t prefix_len = sizeof(osc9_prefix) - 1;
            if ((size_t)(found - transcript) < prefix_len ||
                memcmp(found - prefix_len, osc9_prefix, prefix_len))
                return 0;
            ++found;
        }
        if (drain_terminal())
            break;
        clock_gettime(CLOCK_MONOTONIC, &now);
    } while (now.tv_sec - start.tv_sec < 45);
    fprintf(stderr, "Missing terminal output: %s\n", marker);
    return -1;
}

static int wait_for_turn(const char *reply)
{
    char notification[64];
    snprintf(notification, sizeof(notification), "\033]9;%s\007", reply);
    return wait_for(reply) || wait_for(notification);
}

static int termios_equal(const struct termios *a, const struct termios *b)
{
    return a->c_iflag == b->c_iflag && a->c_oflag == b->c_oflag &&
           a->c_cflag == b->c_cflag && a->c_lflag == b->c_lflag &&
           !memcmp(a->c_cc, b->c_cc, NCCS) &&
           cfgetispeed(a) == cfgetispeed(b) && cfgetospeed(a) == cfgetospeed(b);
}

int main(int argc, char **argv)
{
    if (argc != 2) {
        fputs("Usage: codex-tui-drive CODEX_BINARY\n", stderr);
        return 2;
    }
    struct winsize size = {.ws_row = 40, .ws_col = 120};
    /* TCGETS can leave the unused tail of libc's c_cc array untouched. */
    struct termios before = {0}, after = {0};
    int slave;
    if (openpty(&master, &slave, NULL, NULL, &size) || tcgetattr(slave, &before)) {
        perror("prepare PTY");
        return 1;
    }
    pid_t child = fork();
    if (child < 0) {
        perror("fork");
        return 1;
    }
    if (child == 0) {
        close(master);
        if (login_tty(slave)) {
            perror("login_tty");
            _exit(1);
        }
        execlp(argv[1], argv[1], "--dangerously-bypass-approvals-and-sandbox", (char *)NULL);
        perror("exec Codex");
        _exit(127);
    }

    int result = 1;
    int status = 0;
    /* Simulate lost focus so Codex reports completed turns via OSC 9. */
    if (!wait_for("OpenAI Codex") && !wait_for("gpt-5.4 default") &&
        !send_keys("\033[O") &&
        !send_keys("\033[200~Codex fixture first turn\033[201~\r") &&
        !wait_for_turn("FixtureReplyOne") &&
        !send_keys("\033[200~Codex fixture second turn\033[201~\r") &&
        !wait_for_turn("FixtureReplyTwo") && !send_keys("/exit") &&
        !wait_for("exit Codex") && !send_keys("\r")) {
        struct timespec start, now;
        const struct timespec reap_poll = {.tv_nsec = 10 * 1000 * 1000};
        clock_gettime(CLOCK_MONOTONIC, &start);
        for (;;) {
            pid_t done = waitpid(child, &status, WNOHANG);
            if (done == child) {
                child = 0;
                if (!WIFEXITED(status) || WEXITSTATUS(status) != 0)
                    fprintf(stderr, "Codex exit failed (status=%d)\n", status);
                else if (tcgetattr(slave, &after) != 0)
                    perror("read terminal attributes after Codex exit");
                else if (!termios_equal(&before, &after))
                    fputs("Codex did not restore terminal attributes\n", stderr);
                else
                    result = 0;
                break;
            }
            if (done < 0 && errno != EINTR) {
                perror("wait for Codex exit");
                break;
            }
            clock_gettime(CLOCK_MONOTONIC, &now);
            /* The embedded app server has multiple five-second shutdown waits. */
            if (now.tv_sec - start.tv_sec >= 30) {
                fputs("Timed out waiting for Codex exit\n", stderr);
                break;
            }
            /* The PTY can stop producing output before the child is reaped. */
            if (drain_terminal())
                nanosleep(&reap_poll, NULL);
        }
    }
    if (child > 0) {
        kill(-child, SIGKILL);
        kill(child, SIGKILL);
        while (waitpid(child, NULL, 0) < 0 && errno == EINTR) {}
    }
    /* Keep the raw capture for diagnosing a failed display or input assertion. */
    FILE *log = fopen("../tui.log", "wb");
    if (log) {
        fwrite(transcript, 1, used, log);
        fclose(log);
    }
    if (result)
        fwrite(transcript, 1, used, stderr);
    close(slave);
    close(master);
    return result;
}
