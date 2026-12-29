// SPDX-License-Identifier: MIT
// socket.c uses just ARRAY_SIZE from the Linux harness. Its error path
// expects the GNU pointer-returning strerror_r, while musl returns int.
#pragma once
#include <string.h>
#define ARRAY_SIZE(array) (sizeof(array) / sizeof((array)[0]))

static inline const char *socket_error_string(int code, char *buffer, size_t capacity)
{
    if (strerror_r(code, buffer, capacity) == 0)
        return buffer;
    return "Unknown error";
}

#define strerror_r socket_error_string

// The cross toolchain predates AF_MCTP (45). Keep the unsupported-family
// probe at Linux v7.1 include/linux/socket.h's first invalid family.
#if AF_MAX < 46
#undef AF_MAX
#define AF_MAX 46
#endif
