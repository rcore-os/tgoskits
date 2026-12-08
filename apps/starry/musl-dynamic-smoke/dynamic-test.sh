#!/bin/sh
rc=0

/usr/bin/dynamic-test
step_rc=$?
[ "$step_rc" -ne 0 ] && rc="$step_rc"

/usr/bin/loader-advanced-test
step_rc=$?
[ "$step_rc" -ne 0 ] && rc="$step_rc"

LD_PRELOAD=/usr/lib/musl-adv/libpreload_hook.so \
STARRY_PRELOAD_PROBE=real-val \
STARRY_PRELOAD_PASSTHROUGH=keep-me \
/usr/bin/loader-advanced-test --preload-check
step_rc=$?
[ "$step_rc" -ne 0 ] && rc="$step_rc"

echo "DYNAMIC_MUSL_TEST_DONE RC=$rc"
exit "$rc"
