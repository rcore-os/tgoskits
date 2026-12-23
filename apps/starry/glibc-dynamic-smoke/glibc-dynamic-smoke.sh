#!/bin/sh
overall_rc=0

echo "=== GLIBC BASIC TEST ==="
/usr/bin/glibc-dynamic-smoke
rc=$?
echo "GLIBC_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== PROC_SELF_EXE TEST ==="
/usr/bin/proc-self-exe-test
rc=$?
echo "PROC_SELF_EXE_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== PTHREAD TEST ==="
/usr/bin/pthread-test
rc=$?
echo "PTHREAD_TEST_DONE RC=$rc"
[ "$rc" -ne 0 ] && overall_rc=1

echo "=== REGEX TEST ==="
/usr/bin/regex-test
rc=$?
echo "REGEX_TEST_DONE RC=$rc"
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

if [ "$overall_rc" -eq 0 ]; then
    echo "=== ALL TESTS COMPLETED ==="
else
    echo "=== TESTS FAILED RC=$overall_rc ==="
fi
exit "$overall_rc"
