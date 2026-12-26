#pragma once

/* Exit status contract for Starry system tests and their runner. */
enum {
    STARRY_TEST_STATUS_PASS = 0,
    STARRY_TEST_STATUS_FAIL = 1,
    STARRY_TEST_STATUS_TIMEOUT = 124,
    STARRY_TEST_STATUS_CLEANUP_FAILED = 125, /* Also used for runner infrastructure errors. */
    STARRY_TEST_STATUS_EXEC_FAILED = 127,
    STARRY_TEST_STATUS_SIGNAL_BASE = 128,
};
