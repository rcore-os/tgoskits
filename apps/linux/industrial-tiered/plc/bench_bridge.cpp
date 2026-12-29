// SPDX-License-Identifier: GPL-3.0-only
// C ABI bridge from bench_scan to the compiled ST interlock and PID blocks.

#include "generated.hpp"

#include <stdint.h>

namespace {

// The benchmark runs on the single PLC task thread. Every input and output is
// rewritten on each call, so reusing the compiled ST instance avoids per-call
// construction overhead without carrying controller state between calls.
strucpp::PIDCONTROLLER bench_pid_fb;

}  // namespace

extern "C" int32_t bench_pid(
    int32_t target,
    int32_t feedback,
    int32_t integral,
    int32_t prev_error,
    int32_t enable,
    int32_t fault,
    int32_t *next_integral,
    int32_t *next_error) {
    // A fresh interlock keeps each station independent from the previous one.
    strucpp::SAFETYINTERLOCK interlock;
    interlock.ENABLE_REQUEST = (enable != 0);
    interlock.EMERGENCY_STOP = false;
    interlock.FEEDBACK_OK = true;
    interlock.FAULT = (fault != 0);
    interlock.RESET = (fault == 0);
    interlock();

    bench_pid_fb.TARGET = target;
    bench_pid_fb.FEEDBACK = feedback;
    bench_pid_fb.INTEGRAL = integral;
    bench_pid_fb.PREV_ERROR = prev_error;
    bench_pid_fb.ENABLE = interlock.PERMIT;
    bench_pid_fb.FAULT = (fault != 0);
    bench_pid_fb();

    *next_integral = bench_pid_fb.NEXT_INTEGRAL.get();
    *next_error = bench_pid_fb.NEXT_ERROR.get();
    return bench_pid_fb.OUTPUT.get();
}
