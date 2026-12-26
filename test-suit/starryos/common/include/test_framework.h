#pragma once

/* 必须在最前面定义，确保 pipe2/gettid 等可用 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

/*
 * StarryOS Syscall Test Framework
 *
 * 极简独立测试框架：每个文件测一个 syscall，独立编译运行。
 * 目标：出错时精确定位到 源文件:行号 -> 哪个调用 -> 什么结果
 *
 * 用法:
 *   TEST_START("测试名");
 *   CHECK(call == expected, "描述");
 *   CHECK_ERR(call, EBADF, "描述");
 *   TEST_DONE();
 */

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "test_status.h"

/* The system runner owns STARRY_TEST_TMPDIR; a case owns every resource
 * created inside it. Accept a single relative component, not an arbitrary
 * path that could escape the case workspace. */
static inline int test_workspace_path(char *path, size_t capacity, const char *name)
{
    const char *workspace = getenv("STARRY_TEST_TMPDIR");
    if (workspace == NULL || workspace[0] != '/' || name == NULL ||
        name[0] == '\0' || strchr(name, '/') != NULL ||
        strcmp(name, ".") == 0 || strcmp(name, "..") == 0) {
        errno = EINVAL;
        return -1;
    }
    int written = snprintf(path, capacity, "%s/%s", workspace, name);
    if (written < 0 || (size_t)written >= capacity) {
        errno = ENAMETOOLONG;
        return -1;
    }
    return 0;
}

static int __pass = 0;
static int __fail = 0;
static int __cleanup_failure = 0;
static const char *__test_name = __FILE__;

/* ---- 核心: 带文件名+行号的检查宏 ---- */

/* 检查条件为真 */
#define CHECK(cond, msg) do {                                           \
    if (cond) {                                                         \
        printf("  PASS | %s:%d | %s\n", __FILE__, __LINE__, msg);      \
        __pass++;                                                       \
    } else {                                                            \
        printf("  FAIL | %s:%d | %s | errno=%d (%s)\n",                 \
               __FILE__, __LINE__, msg, errno, strerror(errno));        \
        __fail++;                                                       \
    }                                                                   \
} while (0)

/* 检查 syscall 返回特定值 */
#define CHECK_RET(call, expected, msg) do {                             \
    errno = 0;                                                          \
    long _r = (long)(call);                                             \
    long _e = (long)(expected);                                         \
    if (_r == _e) {                                                     \
        printf("  PASS | %s:%d | %s (ret=%ld)\n",                       \
               __FILE__, __LINE__, msg, _r);                            \
        __pass++;                                                       \
    } else {                                                            \
        printf("  FAIL | %s:%d | %s | expected=%ld got=%ld | errno=%d (%s)\n", \
               __FILE__, __LINE__, msg, _e, _r, errno, strerror(errno)); \
        __fail++;                                                       \
    }                                                                   \
} while (0)

/* 检查 syscall 失败且 errno 符合预期 */
#define CHECK_ERR(call, exp_errno, msg) do {                            \
    errno = 0;                                                          \
    long _r = (long)(call);                                             \
    if (_r == -1 && errno == (exp_errno)) {                             \
        printf("  PASS | %s:%d | %s (errno=%d as expected)\n",          \
               __FILE__, __LINE__, msg, errno);                         \
        __pass++;                                                       \
    } else {                                                            \
        printf("  FAIL | %s:%d | %s | expected errno=%d got ret=%ld errno=%d (%s)\n", \
               __FILE__, __LINE__, msg, (int)(exp_errno), _r, errno,     \
               strerror(errno));                                        \
        __fail++;                                                       \
    }                                                                   \
} while (0)

static inline void test_check_cleanup(int ok, const char *msg, int error,
                                      const char *file, int line)
{
    if (ok) {
        printf("  PASS | %s:%d | %s\n", file, line, msg);
        __pass++;
    } else {
        printf("  FAIL | %s:%d | cleanup_failure | case=%s | %s | errno=%d (%s)\n",
               file, line, __test_name, msg, error,
               error != 0 ? strerror(error) : "no errno reported");
        __fail++;
        __cleanup_failure++;
    }
    errno = error;
}

/* Use msg to identify the resource and the cleanup operation. The condition
 * runs once; errno from that evaluation survives the diagnostic. Clear stale
 * errno before checking a postcondition that does not set it, or supply the
 * saved errno of a cleanup operation whose result was already evaluated. */
#define CHECK_CLEANUP(cond, msg) do {                                   \
    int __cleanup_ok = !!(cond);                                        \
    int __cleanup_errno = errno;                                        \
    test_check_cleanup(__cleanup_ok, (msg), __cleanup_errno,             \
                       __FILE__, __LINE__);                             \
} while (0)

/* TEST_START labels a scenario without resetting the cumulative counters.
 * The name must remain valid through its cleanup checks. */
#define TEST_START(name) do {                                           \
    __test_name = (name);                                               \
    printf("================================================\n");      \
    printf("  TEST: %s\n", __test_name);                                 \
    printf("  FILE: %s\n", __FILE__);                                    \
    printf("================================================\n");      \
} while (0)

#define TEST_DONE() do {                                                \
    printf("------------------------------------------------\n");       \
    printf("  DONE: %d pass, %d fail\n", __pass, __fail);                \
    if (__cleanup_failure > 0) {                                        \
        printf("  cleanup_failure=%d\n", __cleanup_failure);            \
    }                                                                   \
    printf("================================================\n\n");     \
    return __cleanup_failure > 0 ? STARRY_TEST_STATUS_CLEANUP_FAILED :   \
           __fail > 0 ? STARRY_TEST_STATUS_FAIL : STARRY_TEST_STATUS_PASS; \
} while (0)
