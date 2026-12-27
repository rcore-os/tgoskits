#pragma once

#include <errno.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* Consume the runner's optional one-shot live channel. Ordinary invocations
 * write to stdout; an explicitly invalid channel is a test setup failure. */
static inline int test_control_ready(const char *message)
{
    const char *value = getenv("STARRY_TEST_CONTROL_FD");
    int output = STDOUT_FILENO;
    int owned = value != NULL;
    if (owned) {
        char *end;
        errno = 0;
        long descriptor = strtol(value, &end, 10);
        if (errno != 0 || end == value || *end != '\0' ||
            descriptor <= STDERR_FILENO || descriptor > INT_MAX) {
            errno = EINVAL;
            return -1;
        }
        output = (int)descriptor;
        if (unsetenv("STARRY_TEST_CONTROL_FD") != 0) {
            int saved = errno;
            close(output);
            errno = saved;
            return -1;
        }
    }

    const char *cursor = message;
    size_t remaining = strlen(message);
    int result = 0;
    while (remaining != 0) {
        ssize_t count = write(output, cursor, remaining);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) {
            if (count == 0) errno = EIO;
            result = -1;
            break;
        }
        cursor += count;
        remaining -= (size_t)count;
    }
    int saved = errno;
    if (owned && close(output) != 0 && result == 0) return -1;
    errno = saved;
    return result;
}
