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

echo "DYNAMIC_MUSL_TEST_DONE RC=$overall_rc"
exit "$overall_rc"
