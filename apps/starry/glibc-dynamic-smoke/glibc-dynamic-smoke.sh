#!/bin/sh
echo "=== GLIBC BASIC TEST ==="
/usr/bin/glibc-dynamic-smoke
echo "GLIBC_TEST_DONE RC=$?"

echo "=== PROC_SELF_EXE TEST ==="
/usr/bin/proc-self-exe-test
echo "PROC_SELF_EXE_TEST_DONE RC=$?"

echo "=== PTHREAD TEST ==="
/usr/bin/pthread-test
echo "PTHREAD_TEST_DONE RC=$?"

echo "=== REGEX TEST ==="
/usr/bin/regex-test
echo "REGEX_TEST_DONE RC=$?"

echo "=== DLOPEN TLS THREADS TEST ==="
/usr/bin/dlopen-tls-test
echo "DLOPEN_TLS_TEST_DONE RC=$?"

echo "=== SIGNAL TEST ==="
/usr/bin/signal-test
echo "SIGNAL_TEST_DONE RC=$?"

echo "=== LOCALE TEST ==="
/usr/bin/locale-test
echo "LOCALE_TEST_DONE RC=$?"

echo "=== ALL TESTS COMPLETED ==="
