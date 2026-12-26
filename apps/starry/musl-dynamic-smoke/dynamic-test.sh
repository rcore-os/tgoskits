#!/bin/sh
overall_rc=0

echo "=== MUSL BASIC TEST ==="
/usr/bin/dynamic-test
rc=$?
echo "MUSL_BASIC_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== DLOPEN TLS THREADS TEST ==="
/usr/bin/dlopen-tls-test
rc=$?
echo "DLOPEN_TLS_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== SIGNAL TEST ==="
/usr/bin/signal-test
rc=$?
echo "SIGNAL_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== LOCALE TEST ==="
/usr/bin/locale-test
rc=$?
echo "LOCALE_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== LOADER ADVANCED TEST ==="
/usr/bin/loader-advanced-test
rc=$?
echo "LOADER_ADVANCED_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== LD_PRELOAD + RTLD_NEXT TEST ==="
LD_PRELOAD=/usr/lib/musl-adv/libpreload_hook.so \
STARRY_PRELOAD_PROBE=real-val \
STARRY_PRELOAD_PASSTHROUGH=keep-me \
/usr/bin/loader-advanced-test --preload-check
rc=$?
echo "LD_PRELOAD_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "DYNAMIC_MUSL_TEST_DONE RC=$overall_rc"
exit "$overall_rc"
